//! Cranelift compilation context and main entry point.
//!
//! When compiling many small functions, it is important to avoid repeatedly allocating and
//! deallocating the data structures needed for compilation. The `Context` struct is used to hold
//! on to memory allocations between function compilations.
//!
//! The context does not hold a `TargetIsa` instance which has to be provided as an argument
//! instead. This is because an ISA instance is immutable and can be used by multiple compilation
//! contexts concurrently. Typically, you would have one context per compilation thread and only a
//! single ISA instance.

use crate::alias_analysis::AliasAnalysis;
use crate::dominator_tree::DominatorTree;
use crate::egraph::EgraphPass;
use crate::flowgraph::ControlFlowGraph;
use crate::inline::{Inline, do_inlining};
use crate::ir::Function;
use crate::isa::TargetIsa;
use crate::loop_analysis::LoopAnalysis;
use crate::machinst::{CompiledCode, CompiledCodeStencil};
use crate::nan_canonicalization::do_nan_canonicalization;
use crate::remove_constant_phis::do_remove_constant_phis;
use crate::result::{CodegenResult, CompileResult};
use crate::settings::{FlagsOrIsa, OptLevel};
use crate::trace;
use crate::unreachable_code::eliminate_unreachable_code;
use crate::verifier::{VerifierErrors, VerifierResult, verify_context};
use crate::{CompileError, timing};
#[cfg(feature = "souper-harvest")]
use alloc::string::String;
use alloc::vec::Vec;
use cranelift_control::ControlPlane;
use target_lexicon::Architecture;

#[cfg(feature = "souper-harvest")]
use crate::souper_harvest::do_souper_harvest;

std::thread_local! {
    static PLIRON_TLS_FS_INSTS: core::cell::RefCell<crate::FxHashSet<crate::ir::Inst>> =
        core::cell::RefCell::new(crate::FxHashSet::default());
    static PLIRON_TLS_FS_VALS: core::cell::RefCell<crate::FxHashSet<crate::ir::Value>> =
        core::cell::RefCell::new(crate::FxHashSet::default());
}

#[cfg(feature = "x86")]
pub(crate) fn pliron_tls_fs_inst(inst: crate::ir::Inst) -> bool {
    PLIRON_TLS_FS_INSTS.with(|c| c.borrow().contains(&inst))
}

#[cfg(feature = "x86")]
pub(crate) fn pliron_tls_fs_val(val: crate::ir::Value) -> bool {
    PLIRON_TLS_FS_VALS.with(|c| c.borrow().contains(&val))
}

/// Persistent data structures and compilation pipeline.
pub struct Context {
    /// The function we're compiling.
    pub func: Function,

    /// The control flow graph of `func`.
    pub cfg: ControlFlowGraph,

    /// Dominator tree for `func`.
    pub domtree: DominatorTree,

    /// Loop analysis of `func`.
    pub loop_analysis: LoopAnalysis,

    /// PLIRON: the last `egraph_pass`'s `(survivor, original)` value
    /// pairs (`egraph::Stats::renames`), for clients that keep facts
    /// keyed on values.
    pub egraph_renames: Vec<(crate::ir::Value, crate::ir::Value, bool)>,

    /// PLIRON: true if the last `egraph_pass` reported any mutation
    /// (CFG change, value rename/clone, GVN/rewrite/alias/hoist/remat
    /// stat, or instruction-count delta). Separate from pass execution
    /// so clients can preserve fixed-point/effect tracking without
    /// altering "ran" denominators.
    pub egraph_changed: bool,

    /// PLIRON: coarse mutation-domain mask from the last `egraph_pass`
    /// (`EGRAPH_EFF_*` bits). `egraph_changed` is `egraph_effects != 0`.
    pub egraph_effects: u32,

    /// Result of MachBackend compilation, if computed.
    pub(crate) compiled_code: Option<CompiledCode>,

    /// Flag: do we want a disassembly with the CompiledCode?
    pub want_disasm: bool,

    /// Reused register allocator context.
    pub(crate) regalloc_ctx: regalloc2::Ctx,
}

impl Context {
    /// PLIRON: `egraph_effects` bit: CFG/terminator possibly changed.
    pub const EGRAPH_EFF_CFG: u32 = 1 << 0;
    /// PLIRON: `egraph_effects` bit: alias analysis removed load/store.
    pub const EGRAPH_EFF_MEM: u32 = 1 << 1;
    /// PLIRON: `egraph_effects` bit: pure GVN/rewrite/remat/hoist/rename.
    pub const EGRAPH_EFF_PURE: u32 = 1 << 2;
    /// PLIRON: `egraph_effects` bit: skeleton inst simplified or GVN'd.
    pub const EGRAPH_EFF_SKEL: u32 = 1 << 3;

    /// Allocate a new compilation context.
    ///
    /// The returned instance should be reused for compiling multiple functions in order to avoid
    /// needless allocator thrashing.
    pub fn new() -> Self {
        Self::for_function(Function::new())
    }

    /// Allocate a new compilation context with an existing Function.
    ///
    /// The returned instance should be reused for compiling multiple functions in order to avoid
    /// needless allocator thrashing.
    pub fn for_function(func: Function) -> Self {
        Self {
            func,
            cfg: ControlFlowGraph::new(),
            domtree: DominatorTree::new(),
            loop_analysis: LoopAnalysis::new(),
            egraph_renames: Vec::new(),
            egraph_changed: false,
            egraph_effects: 0,
            compiled_code: None,
            want_disasm: false,
            regalloc_ctx: regalloc2::Ctx::default(),
        }
    }

    /// Clear all data structures in this context.
    pub fn clear(&mut self) {
        self.func.clear();
        self.cfg.clear();
        self.domtree.clear();
        self.loop_analysis.clear();
        self.compiled_code = None;
        self.want_disasm = false;
    }

    /// Returns the compilation result for this function, available after any `compile` function
    /// has been called.
    pub fn compiled_code(&self) -> Option<&CompiledCode> {
        self.compiled_code.as_ref()
    }

    /// Returns the compilation result for this function, available after any `compile` function
    /// has been called.
    pub fn take_compiled_code(&mut self) -> Option<CompiledCode> {
        self.compiled_code.take()
    }

    /// Set the flag to request a disassembly when compiling with a
    /// `MachBackend` backend.
    pub fn set_disasm(&mut self, val: bool) {
        self.want_disasm = val;
    }

    /// Compile the function, and emit machine code into a `Vec<u8>`.
    #[deprecated = "use Context::compile"]
    pub fn compile_and_emit(
        &mut self,
        isa: &dyn TargetIsa,
        mem: &mut Vec<u8>,
        ctrl_plane: &mut ControlPlane,
    ) -> CompileResult<'_, &CompiledCode> {
        let compiled_code = self.compile(isa, ctrl_plane)?;
        mem.extend_from_slice(compiled_code.code_buffer());
        Ok(compiled_code)
    }

    /// Internally compiles the function into a stencil.
    ///
    /// Public only for testing and fuzzing purposes.
    pub fn compile_stencil(
        &mut self,
        isa: &dyn TargetIsa,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<CompiledCodeStencil> {
        static PRECOMPILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let result;
        trace!("****** START compiling {}", self.func.display_spec());
        {
            let _tt = timing::compile();

            self.verify_if(isa)?;
            crate::machinst::vcode::PLIRON_SPLIT_BLOCK.with(|c| c.set(None));
            crate::machinst::vcode::PLIRON_SPLIT_SRET.with(|c| *c.borrow_mut() = None);
            self.optimize(isa, ctrl_plane)?;
            // PLIRON: debug hook — dump the CLIF in its final pre-isel form.
            if *PRECOMPILE.get_or_init(|| std::env::var_os("PLIRON_PRECOMPILE").is_some()) {
                eprintln!("==== clif {} precompile ====\n{}", self.func.name, self.func.display());
            }
            result = isa.compile_function(
                &self.func,
                &self.domtree,
                &mut self.regalloc_ctx,
                self.want_disasm,
                ctrl_plane,
            );
        }
        trace!("****** DONE compiling {}\n", self.func.display_spec());
        result
    }

    /// Optimize the function, performing all compilation steps up to
    /// but not including machine-code lowering and register
    /// allocation.
    ///
    /// Public only for testing purposes.
    pub fn optimize(
        &mut self,
        isa: &dyn TargetIsa,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<()> {
        static COMPILE_EGRAPH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static POSTOPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        log::debug!(
            "Number of CLIF instructions to optimize: {}",
            self.func.dfg.num_insts()
        );
        log::debug!(
            "Number of CLIF blocks to optimize: {}",
            self.func.dfg.num_blocks()
        );

        let opt_level = isa.flags().opt_level();
        crate::trace!(
            "Optimizing (opt level {:?}):\n{}",
            opt_level,
            self.func.display()
        );

        if isa.flags().enable_nan_canonicalization() {
            self.canonicalize_nans(isa)?;
        }

        self.verify_if(isa)?;

        // PLIRON: the pliron pipeline seeds `cfg`/`domtree` with the
        // analyses it already built for this exact function state —
        // only recompute what's missing.
        if !self.cfg.is_valid() {
            self.compute_cfg();
        }
        if !self.domtree.is_valid() {
            self.compute_domtree();
        }
        self.eliminate_unreachable_code(isa)?;
        self.remove_constant_phis(isa)?;

        self.func.dfg.resolve_all_aliases();

        if opt_level != OptLevel::None
            && matches!(isa.triple().architecture, target_lexicon::Architecture::X86_64)
        {
            self.null_select_addr();
        }

        let slot_forwarded = if opt_level != OptLevel::None {
            self.stack_slot_byte_fwd(isa)
        } else {
            false
        };

        // PLIRON: `PLIRON_COMPILE_EGRAPH=0` skips the compile-path
        // egraph entirely — the pliron pipeline already covers its
        // rewrites, and this measures what it still buys.
        let egraph_safe = opt_level != OptLevel::None && self.egraph_safe();
        if opt_level != OptLevel::None && !egraph_safe {
            self.egsafe_debug();
        }
        if egraph_safe
            && *COMPILE_EGRAPH
                .get_or_init(|| std::env::var("PLIRON_COMPILE_EGRAPH").as_deref() != Ok("0"))
        {
            self.egraph_pass(isa, ctrl_plane)?;
            if slot_forwarded {
                self.fold_const_brif(isa)?;
            }
        }
        // PLIRON (`PLIRON_A64_LOADSINK_POST=1`, opt-in, aarch64 only): sink
        // non-volatile `notrap` loads (and single-use `splat(load)` pairs) to
        // right before their first same-block use inside load-heavy effect-free
        // epochs *after* compile-path `egraph_pass()` so egraph elaboration
        // does not undo the sink (CubeCL `direct_conv2d` `nin_16_nout_16`:
        // 46 -> 14 inner spills, `conv96` -24.3%).
        if opt_level != OptLevel::None
            && matches!(isa.triple().architecture, target_lexicon::Architecture::Aarch64(_))
        {
            self.a64_sink_loads_post();
        }

        // PLIRON: cursor-bump hoisting (see below). Runs after the
        // egraph because its elaborator sinks pure insts toward their
        // uses and would undo the placement. The hoist exists to expose
        // the aarch64 post-index fusion (PLIRON_PATCH.md #116); x64 has
        // no post-index addressing mode, so the early bump only costs a
        // remat `sub` in every other block that reads the base (arrayvec find_all scan, +2 insts/element). Off on x64
        // unless forced; `PLIRON_BUMPHOIST=0` still disables everywhere.
        // The pass is phased (hoist / dup-fold / remat — see `bump_hoist`);
        // the x64 skip is per-phase inside, so the pure-win dup fold can
        // run there without the harmful hoist.
        self.bump_hoist(matches!(
            isa.triple().architecture,
            target_lexicon::Architecture::X86_64
        ));
        if opt_level != OptLevel::None {
            self.latch_eq_shift();
            self.latch_eq_inv();
            self.guard_hoist();
            self.cold_join_param_proj();
            self.join_shift_unpack();
            self.const_join_thread();
            self.merge_single_pred_jumps();
            // PLIRON (`PLIRON_SLOT_BYTEFWD_POST`, default on, `=0` off): threading the
            // constant edges out of a join and merging what is left can leave
            // the join's `brif` testing the last edge's constant. Fold it, so
            // the block behind it has one predecessor again, then forward
            // slot bytes and drop dead slot stores once more.
            static SLOT_POST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *SLOT_POST.get_or_init(|| {
                std::env::var("PLIRON_SLOT_BYTEFWD_POST").as_deref() != Ok("0")
            }) {
                if self.fold_const_brif(isa)? {
                    self.merge_single_pred_jumps();
                }
                if self.stack_slot_byte_fwd(isa) {
                    self.fold_const_brif(isa)?;
                }
            }
            self.affine_const_select_cse();
            self.dedup_single_pred_alu();
            self.narrow_band_cse();
        }

        // PLIRON: rematerializable-address sinking (see below). Runs
        // after the egraph for the same reason: elaboration hoists a
        // `tls_value`/`symbol_value`/`func_addr` out of the loop its
        // only uses sit in, buying it a loop-spanning live range (and
        // regalloc2 boundary moves on every region crossing).
        // Default off on x86-64 too since 2026-12-26 (`PLIRON_REMATSINK=1`
        // restores sinking): with `PLIRON_ELABKEEP_SYM` keeping lookup-table
        // bases hoisted, sinking `symbol_value` into every use block in a
        // loop emitted duplicate `leaq (%rip)` per iteration (`httparse`
        // x86-64 -2.12M alone, -5.24M with `BUNROLL_REL`; `image` -0.74M,
        // `tokio` -0.12M; 10/10 popular crates within +0.01%).
        self.remat_sink(false);
        let is_windows = isa.triple().operating_system == target_lexicon::OperatingSystem::Windows;
        crate::machinst::vcode::PLIRON_SPLIT_BLOCK.with(|c| c.set(None));
        crate::machinst::vcode::PLIRON_SPLIT_SRET.with(|c| *c.borrow_mut() = None);
        crate::machinst::vcode::PLIRON_SW_OFF.with(|c| c.set(is_windows));
        crate::machinst::vcode::PLIRON_TARGET_WINDOWS.with(|c| c.set(is_windows));
        if matches!(isa.triple().architecture, target_lexicon::Architecture::Aarch64(_)) {
            self.const_sink();
            self.exit_const_sink();
            self.edge_const_sink();
            self.dup_param_elim();
            self.load_remat();
            self.amode_split();
            if !is_windows {
                self.shrink_split(false);
            }
            self.pliron_constsink();
        } else if matches!(isa.triple().architecture, target_lexicon::Architecture::X86_64) {
            static X64_CONST_EDGE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if opt_level != OptLevel::None
                && *X64_CONST_EDGE
                    .get_or_init(|| std::env::var("PLIRON_X64_CONST_EDGE").as_deref() != Ok("0"))
            {
                static X64_EXIT_CONST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if *X64_EXIT_CONST
                    .get_or_init(|| std::env::var("PLIRON_X64_EXIT_CONST").as_deref() == Ok("1"))
                {
                    self.exit_const_sink();
                }
                self.edge_const_sink();
            }
            // PLIRON: shrink-splitting is architecture-neutral. x86-64 has
            // the backend `pliron_frame_free` hook it needs, but Windows SEH
            // `UNWIND_INFO` requires a single linear `[0..SizeOfProlog)`
            // prologue (<= 255 B on Win64) and cannot represent an interior
            // shrink-wrapped save block.
            if !is_windows {
                self.shrink_split(true);
            }
            if opt_level != OptLevel::None {
                self.x64_mul_hilo();
                self.x64_addr_param();
            }
            // PLIRON (`PLIRON_X64_TLS_FS=1`): prepare ELF initial-exec TLS
            // values whose uses are exclusively constant-offset loads/stores
            // (cloning non-foldable cold/other uses into their use blocks) so
            // x86-64 lowering emits `mov sym@GOTTPOFF(%rip), r` + `%fs:[r+off]`.
            self.x64_tls_fs_prep(
                opt_level != OptLevel::None
                    && isa.triple().binary_format == target_lexicon::BinaryFormat::Elf
                    && isa.flags().tls_model() == crate::settings::TlsModel::ElfIe,
            );
        }

        // PLIRON: reorder pure insts so a shared operand's last use lands
        // on a destructive two-address op; elaboration's DFS arg order can
        // strand a later use past a `rotl`-like op, forcing a live-range
        // copy at codegen.
        // PLIRON (`PLIRON_EXITPOST`): after the sinking passes above, which
        // can put a copy of an in-loop value back into an exit block
        // (`amode_split`).
        let burr_blocks = if opt_level != OptLevel::None {
            self.exit_post();
            self.exit_offparam();
            self.derived_loopparam();
            self.x64_seladd_imm(isa);
            self.bool_ne_xor();
            self.load_interleave();
            self.burr_schedule()
        } else {
            crate::FxHashSet::default()
        };
        self.lastuse_schedule(&burr_blocks);
        if opt_level != OptLevel::None {
            self.step_sink();
            self.arg_remat(matches!(
                isa.triple().architecture,
                target_lexicon::Architecture::Aarch64(_) | target_lexicon::Architecture::X86_64
            ));
        }

        if *POSTOPT.get_or_init(|| std::env::var_os("PLIRON_POSTOPT").is_some()) {
            eprintln!(
                "==== clif {} postopt ====\n{}",
                self.func.name,
                self.func.display()
            );
        }

        self.verify_if(isa)?;

        Ok(())
    }

    /// PLIRON (`PLIRON_ARGREMAT`, default on for aarch64 and x86-64 since
    /// 2026-12-22, where it was measured: `=1` on any target, `=0` off;
    /// compile path, last): a call
    /// argument whose value is a `stack_addr` or a one-instruction `iconst`
    /// with other uses gets its own copy of that instruction right before
    /// the call. Otherwise the one value lives from its first use across
    /// the calls in between, in a callee-saved register, and each call
    /// copies it into the argument register (`add x20, sp, #K` then
    /// `mov x8, x20` at every call; LLVM folds the frame index into each
    /// use: `add x8, sp, #K`). The copy costs the instruction the move
    /// did. An original left without uses is removed. Linear: one scan to
    /// count uses, one over the calls.
    fn arg_remat(&mut self, measured_target: bool) {
        use crate::ir::{InstructionData, Opcode, Value};
        const ARG_REMAT_DEFAULT: bool = true;
        static MODE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| match std::env::var("PLIRON_ARGREMAT").as_deref() {
            Ok("0") => Some(false),
            Ok("1") => Some(true),
            _ => None,
        });
        if !mode.unwrap_or(measured_target && ARG_REMAT_DEFAULT) {
            return;
        }
        let one_insn = |ty: crate::ir::Type, k: i64| -> bool {
            let bits = ty.bits();
            if bits > 64 {
                return false;
            }
            let m = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let u = (k as u64) & m;
            let chunks = |x: u64| (0..bits / 16).filter(|i| (x >> (16 * i)) & 0xffff != 0).count();
            chunks(u) <= 1 || chunks(!u & m) <= 1
        };
        let remat = |f: &crate::ir::Function, v: Value| -> Option<crate::ir::Inst> {
            let d = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[d] {
                InstructionData::StackAddr { opcode: Opcode::StackAddr, .. } => Some(d),
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
                    let ty = f.dfg.value_type(v);
                    (ty.is_int() && one_insn(ty, imm.bits())).then_some(d)
                }
                _ => None,
            }
        };
        let mut uses: crate::FxHashMap<Value, u32> = crate::FxHashMap::default();
        let mut calls = Vec::new();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    if remat(&self.func, v).is_some() {
                        *uses.entry(v).or_default() += 1;
                    }
                }
                if self.func.dfg.insts[i].opcode().is_call() {
                    calls.push(i);
                }
            }
        }
        // Values with more than one use; every call use of one gets a copy
        // (the last one too: the original sits ahead of its first use).
        let multi: crate::FxHashSet<Value> =
            uses.iter().filter(|&(_, &n)| n > 1).map(|(&v, _)| v).collect();
        if multi.is_empty() {
            return;
        }
        let mut changed = 0usize;
        for call in calls {
            let nargs = self.func.dfg.inst_args(call).len();
            for k in 0..nargs {
                let v = self.func.dfg.resolve_aliases(self.func.dfg.inst_args(call)[k]);
                if !multi.contains(&v) {
                    continue;
                }
                let Some(d) = remat(&self.func, v) else { continue };
                *uses.get_mut(&v).unwrap() -= 1;
                let c = self.func.dfg.clone_inst(d);
                self.func.layout.insert_inst(c, call);
                let nv = self.func.dfg.first_result(c);
                self.func.dfg.inst_args_mut(call)[k] = nv;
                changed += 1;
            }
        }
        if changed == 0 {
            return;
        }
        // Originals whose every use went to a copy.
        let dead: Vec<_> = uses
            .iter()
            .filter(|&(v, &n)| n == 0 && multi.contains(v))
            .filter_map(|(&v, _)| self.func.dfg.value_def(v).inst())
            .collect();
        for d in dead {
            if self.func.layout.inst_block(d).is_some() {
                self.func.layout.remove_inst(d);
            }
        }
    }

    /// PLIRON (`PLIRON_NULLSEL`, default on for an x86-64 build, `=0` off;
    /// x86-64 compile path): the address
    /// of a `notrap` load or store that is `select c, 0, p` (either arm) is
    /// `p`. The access says it cannot fault and address 0 (plus an offset
    /// inside the first page) is never mapped, so `c` does not pick the null
    /// arm where the access runs. LLVM's instcombine has the same rule
    /// (`load (select c, null, p)` is `load p`).
    ///
    /// The shape is `unwrap_unchecked` on an `Option<&T>` an iterator's
    /// `next` built: the pipeline drops the unreachable `None` arm and the
    /// value stays a select. `str::chars` reads every continuation byte
    /// that way, so each `next_code_point` kept a zero and the selects'
    /// conditions in registers for `cmov`s that decide nothing (syn's
    /// `peek_punct`, a leaf, saved six registers; three without them).
    ///
    /// Only a select whose every use is such an address: it is then unused
    /// and not lowered. One that a branch still tests stays the address
    /// too, or `p` would be a second live value next to it. Two scans.
    /// (Also deciding the other selects on `c` that the access dominates
    /// was measured: 18 more functions, no executed count better.)
    fn null_select_addr(&mut self) {
        use crate::ir::{InstructionData, Opcode, Value, ValueDef};
        use crate::FxHashMap;
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_x64_knob(&ON, "PLIRON_NULLSEL") {
            return;
        }
        // An access this far from null is still in the page nothing maps.
        const NULL_PAGE: i64 = 4096;
        let f = &mut self.func;
        // (access, its select, the select's other arm)
        let mut cands: Vec<(crate::ir::Inst, Value, Value)> = Vec::new();
        for block in f.layout.blocks() {
            for inst in f.layout.block_insts(block) {
                let (addr, flags, offset) = match f.dfg.insts[inst] {
                    InstructionData::Load { arg, flags, offset, .. } => (arg, flags, offset),
                    InstructionData::Store { args: [_, a], flags, offset, .. } => (a, flags, offset),
                    _ => continue,
                };
                if !f.dfg.mem_flags[flags].notrap()
                    || !(0..NULL_PAGE).contains(&i64::from(i32::from(offset)))
                {
                    continue;
                }
                let sel = f.dfg.resolve_aliases(addr);
                let ValueDef::Result(si, 0) = f.dfg.value_def(sel) else { continue };
                let InstructionData::Ternary { opcode: Opcode::Select, args: [_, x, y] } =
                    f.dfg.insts[si]
                else {
                    continue;
                };
                let is_null = |v: Value| match f.dfg.value_def(v) {
                    ValueDef::Result(i, 0) => matches!(
                        f.dfg.insts[i],
                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } if imm.bits() == 0
                    ),
                    _ => false,
                };
                let (x, y) = (f.dfg.resolve_aliases(x), f.dfg.resolve_aliases(y));
                let other = if is_null(x) {
                    y
                } else if is_null(y) {
                    x
                } else {
                    continue;
                };
                cands.push((inst, sel, other));
            }
        }
        if cands.is_empty() {
            return;
        }
        // Uses of the candidates' selects that are not such an address.
        let mut other_uses: FxHashMap<Value, i64> = FxHashMap::default();
        for &(_, sel, _) in &cands {
            *other_uses.entry(sel).or_insert(0) -= 1;
        }
        for block in f.layout.blocks() {
            for inst in f.layout.block_insts(block) {
                for v in f.dfg.inst_values(inst) {
                    if let Some(n) = other_uses.get_mut(&f.dfg.resolve_aliases(v)) {
                        *n += 1;
                    }
                }
            }
        }
        for (inst, sel, other) in cands {
            if other_uses[&sel] != 0 {
                continue;
            }
            match &mut f.dfg.insts[inst] {
                InstructionData::Load { arg, .. } => *arg = other,
                InstructionData::Store { args, .. } => args[1] = other,
                _ => unreachable!(),
            }
        }
    }

    /// PLIRON (`PLIRON_X64_ADDRPARAM`, x86-64, default `1` since 2026-12-14,
    /// `=0` off, `=2` opt-in): what `paramsink` moved onto the edges goes back
    /// into the block when nothing was gained by moving it.
    ///
    /// The pipeline's `paramsink` moves a parameter's pure use chain onto the
    /// incoming edges, where an edge that passes a constant folds it. When
    /// every edge still computes the chain, the move bought nothing and it
    /// costs what the block would have fused:
    ///
    /// * an address. `base + index` (`index` possibly doubled or shifted)
    ///   that is only the address of loads and stores in the block is an
    ///   `lea` on every edge for something the access forms for nothing as
    ///   `(base, index, scale)`, and the `lea` is on the dependency chain of
    ///   the load. miniz_oxide's hash-chain walk is `pos = next[pos]` three
    ///   times a trip, and the latch computed `&next[pos]` for the header's
    ///   load.
    /// * a compare (`=2`). `icmp cc x, k` on every edge is a `cmp; setcc`
    ///   there and a `test; jnz` in the block, for the block's `cmp; jcc`.
    ///
    /// For a parameter `p` of `b` used only by instructions of `b`, whose
    /// argument on every incoming `jump`/`brif` edge is the same operation
    /// with one side the same on all edges (one value that dominates `b`,
    /// the argument of another parameter of `b`, or for a compare one
    /// constant), the parameter takes the other side instead and `b`
    /// rebuilds the operation at its top. An address must be `iadd` and all
    /// of `p`'s uses load/store addresses, and no edge's sum may have another
    /// use (the parameter is `i` itself when all edges pass `iadd i, i` or
    /// `ishl i, k` with one `k`); an edge may
    /// come through a block that only hands a parameter of its own on, whose
    /// edges then carry the sums. A compare's edge results must have no
    /// other use.
    fn x64_addr_param(&mut self) {
        use crate::ir::condcodes::IntCC;
        use crate::ir::{types, Block, BlockArg, BlockCall, Inst, InstructionData, Opcode, Type, Value, ValueDef};
        use crate::{FxHashMap, FxHashSet};
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| match std::env::var("PLIRON_X64_ADDRPARAM").as_deref() {
            Ok("0") => 0,
            Ok("1") => 1,
            Ok("2") => 2,
            _ => crate::pliron_x64_target() as u8,
        });
        if mode == 0 {
            return;
        }
        // How the index side of a sum is built from the value an edge passes.
        #[derive(Clone, Copy, PartialEq)]
        enum Scale {
            One,
            Twice,
            Shl(i64),
        }
        // The side of the operation that is the same on every edge.
        #[derive(Clone, Copy)]
        enum Fixed {
            Value(Value),
            Param(usize),
            Const(i64),
        }
        let entry = self.func.layout.entry_block();
        // Per value: the block of its uses as an instruction operand (`None`
        // when in several), whether one of them is not a load/store address,
        // whether it is passed to a block, and its use count.
        let mut use_block: FxHashMap<Value, Option<Block>> = FxHashMap::default();
        let mut nonaddr: FxHashSet<Value> = FxHashSet::default();
        let mut passed: FxHashSet<Value> = FxHashSet::default();
        let mut nuses: FxHashMap<Value, u32> = FxHashMap::default();
        // Incoming edges per block (branch, destination index); `None` once
        // an edge comes from anything but a `jump` or `brif`.
        let mut incoming: FxHashMap<Block, Option<Vec<(Inst, usize)>>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                let f = &self.func;
                let addr = match f.dfg.insts[i] {
                    InstructionData::Load { arg, .. } => Some(f.dfg.resolve_aliases(arg)),
                    InstructionData::Store { args: [x, a], .. } => {
                        let (x, a) = (f.dfg.resolve_aliases(x), f.dfg.resolve_aliases(a));
                        (x != a).then_some(a)
                    }
                    _ => None,
                };
                for &v in f.dfg.inst_args(i) {
                    let v = f.dfg.resolve_aliases(v);
                    *nuses.entry(v).or_default() += 1;
                    let e = use_block.entry(v).or_insert(Some(b));
                    if *e != Some(b) {
                        *e = None;
                    }
                    if addr != Some(v) {
                        nonaddr.insert(v);
                    }
                }
                let simple = matches!(f.dfg.insts[i].opcode(), Opcode::Jump | Opcode::Brif);
                for (k, bc) in f.dfg.insts[i]
                    .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    for a in bc.args(&f.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = f.dfg.resolve_aliases(v);
                            *nuses.entry(v).or_default() += 1;
                            passed.insert(v);
                        }
                    }
                    let tb = bc.block(&f.dfg.value_lists);
                    let e = incoming.entry(tb).or_insert_with(|| Some(Vec::new()));
                    match e {
                        Some(v) if simple => v.push((i, k)),
                        _ => *e = None,
                    }
                }
            }
        }
        // Every use of `p` is an operand of an instruction of `b`.
        fn local(passed: &FxHashSet<Value>, use_block: &FxHashMap<Value, Option<Block>>, p: Value, b: Block) -> bool {
            !passed.contains(&p) && use_block.get(&p) == Some(&Some(b))
        }
        let mut blocks: Vec<Block> = incoming
            .iter()
            .filter(|(b, e)| e.is_some() && Some(**b) != entry)
            .map(|(&b, _)| b)
            .filter(|&b| {
                self.func.dfg.block_params(b).iter().any(|&p| {
                    let ty = self.func.dfg.value_type(p);
                    local(&passed, &use_block, p, b)
                        && ((ty == types::I64 && !nonaddr.contains(&p)) || (mode >= 2 && ty == types::I8))
                })
            })
            .collect();
        if blocks.is_empty() {
            return;
        }
        blocks.sort_unstable();
        self.compute_cfg();
        self.compute_domtree();
        let iconst_of = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let ValueDef::Result(i, 0) = f.dfg.value_def(v) else { return None };
            match f.dfg.insts[i] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };
        let iadd_of = |f: &crate::ir::Function, v: Value| -> Option<[Value; 2]> {
            let ValueDef::Result(i, 0) = f.dfg.value_def(v) else { return None };
            match f.dfg.insts[i] {
                InstructionData::Binary { opcode: Opcode::Iadd, args } if f.dfg.value_type(v) == types::I64 => {
                    Some([f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1])])
                }
                _ => None,
            }
        };
        let icmp_of = |f: &crate::ir::Function, v: Value| -> Option<(IntCC, [Value; 2])> {
            let ValueDef::Result(i, 0) = f.dfg.value_def(v) else { return None };
            match f.dfg.insts[i] {
                InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args } => {
                    Some((cond, [f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1])]))
                }
                _ => None,
            }
        };
        // `v` as `(i, scale)`: `iadd i, i`, `ishl i, k` with `k` in 1..=3, or `v` itself.
        let scaled = |f: &crate::ir::Function, v: Value| -> (Value, Scale) {
            if let ValueDef::Result(i, 0) = f.dfg.value_def(v) {
                if let InstructionData::Binary { opcode, args } = f.dfg.insts[i] {
                    let (x, y) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
                    if opcode == Opcode::Iadd && x == y {
                        return (x, Scale::Twice);
                    }
                    if opcode == Opcode::Ishl {
                        if let Some(n) = iconst_of(f, y).filter(|n| (1..=3).contains(n)) {
                            return (x, Scale::Shl(n));
                        }
                    }
                }
            }
            (v, Scale::One)
        };
        // Parameters a rebuilt operation reads: they stay as they are.
        let mut pinned: FxHashSet<Value> = FxHashSet::default();
        let mut changed = false;
        // Edges times parameters a block may have: the argument table below
        // is built once per candidate parameter.
        const MAX_ARGS: usize = 1024;
        for b in blocks {
            let edges = incoming[&b].clone().unwrap();
            let Some(first) = self.func.layout.first_inst(b) else { continue };
            let nparams = self.func.dfg.num_block_params(b);
            if !self.domtree.is_reachable(b) || nparams * edges.len() > MAX_ARGS {
                continue;
            }
            for k in 0..nparams {
                let p = self.func.dfg.block_params(b)[k];
                let pty = self.func.dfg.value_type(p);
                if !local(&passed, &use_block, p, b) || pinned.contains(&p) {
                    continue;
                }
                let as_addr = pty == types::I64 && !nonaddr.contains(&p);
                let as_cmp = mode >= 2 && pty == types::I8;
                if !as_addr && !as_cmp {
                    continue;
                }
                // The edges' arguments, resolved; all plain values.
                let f = &self.func;
                let args: Option<Vec<Vec<Value>>> = edges
                    .iter()
                    .map(|&(t, d)| {
                        let bc = f.dfg.insts[t].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[d];
                        bc.args(&f.dfg.value_lists)
                            .map(|a| match a {
                                BlockArg::Value(v) => Some(f.dfg.resolve_aliases(v)),
                                _ => None,
                            })
                            .collect::<Option<Vec<Value>>>()
                            .filter(|a| a.len() == nparams)
                    })
                    .collect();
                let Some(args) = args else { continue };
                let available = |c: Value| match f.dfg.value_def(c) {
                    ValueDef::Result(i, _) => f
                        .layout
                        .inst_block(i)
                        .is_some_and(|cb| cb != b && self.domtree.block_dominates(cb, b)),
                    ValueDef::Param(cb, _) => cb != b && self.domtree.block_dominates(cb, b),
                    _ => false,
                };
                // Side `side` of every edge's operation as one fixed operand.
                let fixed_side = |ops: &[[Value; 2]], side: usize, consts: bool, params: bool| -> Option<Fixed> {
                    let c = ops[0][side];
                    if ops.iter().all(|o| o[side] == c) && available(c) {
                        return Some(Fixed::Value(c));
                    }
                    if consts {
                        if let Some(n) = iconst_of(f, c) {
                            let ty = f.dfg.value_type(c);
                            if ops.iter().all(|o| iconst_of(f, o[side]) == Some(n) && f.dfg.value_type(o[side]) == ty) {
                                return Some(Fixed::Const(n));
                            }
                        }
                    }
                    if !params {
                        return None;
                    }
                    (0..nparams).filter(|&j| j != k).find(|&j| {
                        f.dfg.value_type(f.dfg.block_params(b)[j]) == f.dfg.value_type(c)
                            && ops.iter().zip(&args).all(|(o, a)| o[side] == a[j])
                    }).map(Fixed::Param)
                };
                // (fixed operand, its side, what each edge passes, the
                // passed type, scale, compare condition).
                let mut plan: Option<(Fixed, usize, Vec<Value>, Type, Scale, Option<IntCC>)> = None;
                // The edges to rewrite: (branch, destination, argument).
                let mut leaves: Vec<(Inst, usize, usize)> = edges.iter().map(|&(t, d)| (t, d, k)).collect();
                if as_addr {
                    // An edge may come through a block that only hands one
                    // of its own parameters on to this one (a split edge, a
                    // preheader): then that block's edges carry the sums.
                    leaves.clear();
                    let mut sums: Vec<[Value; 2]> = Vec::new();
                    let mut forwarded = false;
                    let mut work = vec![(b, k, 0u8)];
                    let mut ok = true;
                    'walk: while let Some((blk, idx, depth)) = work.pop() {
                        let Some(Some(es)) = incoming.get(&blk) else {
                            ok = false;
                            break;
                        };
                        for &(t, d) in es {
                            let bc = f.dfg.insts[t].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[d];
                            let Some(BlockArg::Value(v)) = bc.args(&f.dfg.value_lists).nth(idx) else {
                                ok = false;
                                break 'walk;
                            };
                            let v = f.dfg.resolve_aliases(v);
                            if let Some(sum) = iadd_of(f, v) {
                                // A sum something else reads is computed
                                // anyway: nothing to take off the edge.
                                if nuses.get(&v) != Some(&1) {
                                    ok = false;
                                    break 'walk;
                                }
                                leaves.push((t, d, idx));
                                sums.push(sum);
                                continue;
                            }
                            match f.dfg.value_def(v) {
                                ValueDef::Param(db, di)
                                    if db != b
                                        && Some(db) != entry
                                        && depth < 2
                                        && leaves.len() < 16
                                        && !use_block.contains_key(&v)
                                        && nuses.get(&v) == Some(&1) =>
                                {
                                    forwarded = true;
                                    work.push((db, di, depth + 1));
                                }
                                _ => {
                                    ok = false;
                                    break 'walk;
                                }
                            }
                        }
                    }
                    if !ok || sums.is_empty() {
                        continue;
                    }
                    // `iadd` commutes: put the operand the edges share second.
                    let mut found = None;
                    for &c in &sums[0].clone() {
                        if sums.iter().all(|s| s.contains(&c)) {
                            let mut t = sums.clone();
                            for s in t.iter_mut() {
                                if s[1] != c {
                                    s.swap(0, 1);
                                }
                            }
                            if let Some(fx) = fixed_side(&t, 1, false, !forwarded) {
                                found = Some((fx, t));
                                break;
                            }
                        }
                    }
                    if found.is_none() && !forwarded {
                        for j in (0..nparams).filter(|&j| j != k) {
                            if sums.iter().zip(&args).all(|(s, a)| s.contains(&a[j])) {
                                for (s, a) in sums.iter_mut().zip(&args) {
                                    if s[1] != a[j] {
                                        s.swap(0, 1);
                                    }
                                }
                                if let Some(fx) = fixed_side(&sums, 1, false, true) {
                                    found = Some((fx, sums.clone()));
                                }
                                break;
                            }
                        }
                    }
                    let Some((fixed, sums)) = found else { continue };
                    // One scale on every edge, or the plain value.
                    let parts: Vec<(Value, Scale)> = sums.iter().map(|s| scaled(f, s[0])).collect();
                    let scale = parts[0].1;
                    let (pass, scale): (Vec<Value>, Scale) = if parts.iter().all(|x| x.1 == scale) {
                        (parts.iter().map(|x| x.0).collect(), scale)
                    } else {
                        (sums.iter().map(|s| s[0]).collect(), Scale::One)
                    };
                    plan = Some((fixed, 1, pass, types::I64, scale, None));
                } else {
                    let cmps: Option<Vec<(IntCC, [Value; 2])>> = args.iter().map(|a| icmp_of(f, a[k])).collect();
                    let Some(cmps) = cmps else { continue };
                    let cc = cmps[0].0;
                    if cmps.iter().any(|c| c.0 != cc) || args.iter().any(|a| nuses.get(&a[k]) != Some(&1)) {
                        continue;
                    }
                    let ops: Vec<[Value; 2]> = cmps.iter().map(|c| c.1).collect();
                    for side in [1, 0] {
                        let ty = f.dfg.value_type(ops[0][1 - side]);
                        if !ty.is_int() || ty.bits() > 64 || ops.iter().any(|o| f.dfg.value_type(o[1 - side]) != ty) {
                            continue;
                        }
                        if let Some(fx) = fixed_side(&ops, side, true, true) {
                            plan = Some((fx, side, ops.iter().map(|o| o[1 - side]).collect(), ty, Scale::One, Some(cc)));
                            break;
                        }
                    }
                }
                let Some((fixed, side, pass, qty, scale, cc)) = plan else { continue };
                // Rewrite: the parameter carries the varying operand, `b`
                // rebuilds the operation.
                let q = self.func.dfg.replace_block_param(p, qty);
                let emit = |func: &mut crate::ir::Function, data: InstructionData, ty: Type| -> Value {
                    let i = func.dfg.make_inst(data);
                    func.dfg.make_inst_results(i, ty);
                    func.layout.insert_inst(i, first);
                    func.dfg.first_result(i)
                };
                let var = match scale {
                    Scale::One => q,
                    Scale::Twice => {
                        emit(&mut self.func, InstructionData::Binary { opcode: Opcode::Iadd, args: [q, q] }, qty)
                    }
                    Scale::Shl(n) => {
                        let c = emit(
                            &mut self.func,
                            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm: n.into() },
                            qty,
                        );
                        emit(&mut self.func, InstructionData::Binary { opcode: Opcode::Ishl, args: [q, c] }, qty)
                    }
                };
                let fx = match fixed {
                    Fixed::Value(c) => c,
                    Fixed::Param(j) => {
                        // It is an operand in `b` from here on: not a
                        // candidate itself, and not a parameter that only
                        // hands its value on.
                        let pj = self.func.dfg.block_params(b)[j];
                        pinned.insert(pj);
                        let e = use_block.entry(pj).or_insert(Some(b));
                        if *e != Some(b) {
                            *e = None;
                        }
                        pj
                    }
                    Fixed::Const(n) => emit(
                        &mut self.func,
                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm: n.into() },
                        qty,
                    ),
                };
                let ops = if side == 1 { [var, fx] } else { [fx, var] };
                let new = match cc {
                    Some(cond) => emit(
                        &mut self.func,
                        InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: ops },
                        qty,
                    ),
                    None => emit(&mut self.func, InstructionData::Binary { opcode: Opcode::Iadd, args: ops }, qty),
                };
                self.func.dfg.change_to_alias(p, new);
                changed = true;
                debug_assert_eq!(leaves.len(), pass.len());
                for (&(t, d, idx), &nv) in leaves.iter().zip(&pass) {
                    let dfg = &mut self.func.dfg;
                    let (tb, mut new): (Block, Vec<BlockArg>) = {
                        let bc = dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables)[d];
                        (bc.block(&dfg.value_lists), bc.args(&dfg.value_lists).collect())
                    };
                    new[idx] = BlockArg::Value(nv);
                    let nb = BlockCall::new(tb, new.into_iter(), &mut dfg.value_lists);
                    dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[d] = nb;
                }
            }
        }
        if changed {
            // Lowering reads operands as they are stored.
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_X64_MULHILO`, x86-64, default on since 2026-12-14, `=0`
    /// off): one `mul` for both halves of a 64x64 product.
    ///
    /// The pipeline splits a widening multiply into `imul a, b` (low half)
    /// and `umulhi a, b` (high half), which is what aarch64 has instructions
    /// for. On x86-64 `umulhi` is a one-operand `mul` whose low half in
    /// `rax` is thrown away, and the `imul` computes it a second time
    /// (foldhash's folded multiply, once per hashbrown lookup: `mov; mul;
    /// imul; xor` where LLVM has `mul; xor`). When both are in one block
    /// they become `isplit (imul.i128 (uextend a), (uextend b))` at the first
    /// of the two, which the backend lowers to the single `mul` (`imul` for
    /// `smulhi` and `sextend`). Runs after the egraph: a function holding an
    /// `i128` skips it.
    fn x64_mul_hilo(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{types, Inst, InstBuilder, InstructionData, Opcode, Value};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_x64_knob(&ON, "PLIRON_X64_MULHILO") {
            return;
        }
        // Per operand pair: the first `imul`, `umulhi` and `smulhi` of the
        // block with their positions.
        let mut found: FxHashMap<(Value, Value), [Option<(u32, Inst)>; 3]> = FxHashMap::default();
        let mut todo: Vec<(u32, Inst, Inst, Inst, bool, Value, Value)> = Vec::new();
        let mut any = false;
        let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
        for block in blocks {
            found.clear();
            todo.clear();
            let mut pos = 0u32;
            for inst in self.func.layout.block_insts(block) {
                pos += 1;
                let InstructionData::Binary { opcode, args } = self.func.dfg.insts[inst] else {
                    continue;
                };
                let k = match opcode {
                    Opcode::Imul => 0,
                    Opcode::Umulhi => 1,
                    Opcode::Smulhi => 2,
                    _ => continue,
                };
                if self.func.dfg.ctrl_typevar(inst) != types::I64 {
                    continue;
                }
                let a = self.func.dfg.resolve_aliases(args[0]);
                let b = self.func.dfg.resolve_aliases(args[1]);
                let e = found.entry(if a <= b { (a, b) } else { (b, a) }).or_default();
                if e[k].is_none() {
                    e[k] = Some((pos, inst));
                }
            }
            for (&(a, b), e) in &found {
                let Some((pl, lo)) = e[0] else { continue };
                let (ph, hi, signed) = match (e[1], e[2]) {
                    (Some((p, i)), _) => (p, i, false),
                    (None, Some((p, i))) => (p, i, true),
                    (None, None) => continue,
                };
                todo.push((pl.min(ph), if pl < ph { lo } else { hi }, lo, hi, signed, a, b));
            }
            todo.sort_unstable_by_key(|t| t.0);
            for &(_, first, lo, hi, signed, a, b) in &todo {
                let old_lo = self.func.dfg.first_result(lo);
                let old_hi = self.func.dfg.first_result(hi);
                let mut cur = FuncCursor::new(&mut self.func).at_inst(first);
                cur.use_srcloc(first);
                let (xa, xb) = if signed {
                    (cur.ins().sextend(types::I128, a), cur.ins().sextend(types::I128, b))
                } else {
                    (cur.ins().uextend(types::I128, a), cur.ins().uextend(types::I128, b))
                };
                let wide = cur.ins().imul(xa, xb);
                let (new_lo, new_hi) = cur.ins().isplit(wide);
                for (inst, old, new) in [(lo, old_lo, new_lo), (hi, old_hi, new_hi)] {
                    self.func.layout.remove_inst(inst);
                    self.func.dfg.detach_inst_results(inst);
                    self.func.dfg.change_to_alias(old, new);
                }
                any = true;
            }
        }
        if any {
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_STEPSINK=1`, opt-in): a loop step `s = p + k` (or
    /// `p - k`) that the block passes on an edge, with `p` a parameter of
    /// that block, moves down to its first use when every read of `p` in
    /// the block comes before that use. `s` then is `p`'s last use and
    /// lowers in place (`add $1, %r`) instead of into a second register
    /// (`lea 1(%r), %r2`) and a back-edge copy (`mov %r2, %r`).
    ///
    /// The egraph's elaborator already places a pure inst at its use; this
    /// is for the functions it skips (`egraph_safe`: a live `i128`, as in
    /// num-bigint's `mac_with_carry` loops, where `Range::next` leaves
    /// `i + 1` at the top of the body). A read of `p` counts where the
    /// machine reads it: `p * {1,2,4,8}`, `p << {0..3}` and `base + p`
    /// fold into the addressing mode of the loads and stores that use
    /// them, so `p` is live until the last of those, not until the
    /// multiply. A parameter read outside the block, or passed on an
    /// edge, is never moved past. One pass over each block; linear.
    /// PLIRON (`PLIRON_A64_LOADSINK_POST=1`, opt-in, aarch64 only): post-egraph
    /// load-to-first-use sinking inside load-heavy effect-free epochs, mirroring
    /// `pliron_clif_opt::clifpeep::a64_sink_loads_to_first_use`. Also keeps a
    /// contiguous pair of `load.f32x4`s (`+0`, `+16`) anchored together ahead of
    /// the earlier first-use so AArch64 `ldp q, q` pairing survives. Linear O(N).
    fn a64_sink_loads_post(&mut self) {
        use crate::ir::{Block, Inst, InstructionData, Opcode, Value};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_A64_LOADSINK_POST").as_deref() == Ok("1")) {
            return;
        }
        let is_sinkable_load = |func: &crate::ir::Function, inst: Inst| -> bool {
            let fd = match func.dfg.insts[inst] {
                InstructionData::Load {
                    opcode:
                        Opcode::Load
                        | Opcode::Uload8
                        | Opcode::Sload8
                        | Opcode::Uload16
                        | Opcode::Sload16
                        | Opcode::Uload32
                        | Opcode::Sload32,
                    flags,
                    ..
                } => func.dfg.mem_flags[flags],
                _ => return false,
            };
            fd.notrap() && !fd.volatile() && func.dfg.inst_results(inst).len() == 1
        };
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        for b in blocks {
            let mut epoch = 0usize;
            let mut epoch_loads: Vec<u32> = vec![0];
            let mut epoch_vec_loads: Vec<u32> = vec![0];
            let mut load_at: FxHashMap<Value, (Inst, usize, usize)> = FxHashMap::default();
            let mut first_use: FxHashMap<Value, (Inst, usize, usize)> = FxHashMap::default();
            let mut use_cnt: FxHashMap<Value, u32> = FxHashMap::default();
            let mut splat_of: FxHashMap<Value, (Inst, Value, usize)> = FxHashMap::default();
            let mut order: Vec<Value> = Vec::new();
            let mut load_addr: FxHashMap<Value, (Value, i32, u32)> = FxHashMap::default();

            for (pos, inst) in self.func.layout.block_insts(b).enumerate() {
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    if load_at.contains_key(&rv) {
                        first_use.entry(rv).or_insert((inst, pos, epoch));
                        *use_cnt.entry(rv).or_default() += 1;
                    }
                }
                let op = self.func.dfg.insts[inst].opcode();
                if op.can_load() {
                    epoch_loads[epoch] += 1;
                    if self
                        .func
                        .dfg
                        .inst_results(inst)
                        .first()
                        .is_some_and(|&r| self.func.dfg.value_type(r).bytes() == 16)
                    {
                        epoch_vec_loads[epoch] += 1;
                    }
                }
                if is_sinkable_load(&self.func, inst) {
                    let res = self.func.dfg.first_result(inst);
                    load_at.insert(res, (inst, pos, epoch));
                    order.push(res);
                    if let InstructionData::Load { arg, offset, .. } = self.func.dfg.insts[inst] {
                        let ty = self.func.dfg.value_type(res);
                        if ty.bytes() == 16 {
                            load_addr.insert(
                                res,
                                (self.func.dfg.resolve_aliases(arg), offset.into(), ty.bytes()),
                            );
                        }
                    }
                } else if op == Opcode::Splat
                    && self.func.dfg.inst_results(inst).len() == 1
                    && let [arg] = self.func.dfg.inst_args(inst)
                {
                    let ra = self.func.dfg.resolve_aliases(*arg);
                    if load_at.contains_key(&ra) {
                        let sres = self.func.dfg.first_result(inst);
                        load_at.insert(sres, (inst, pos, epoch));
                        splat_of.insert(ra, (inst, sres, epoch));
                    }
                }
                let barrier = op.can_store()
                    || op.is_call()
                    || op.other_side_effects()
                    || (op.can_trap()
                        && !matches!(
                            self.func.dfg.insts[inst],
                            InstructionData::Load { flags, .. }
                                if self.func.dfg.mem_flags[flags].notrap()
                        ));
                if barrier {
                    epoch += 1;
                    epoch_loads.push(0);
                    epoch_vec_loads.push(0);
                }
            }
            if order.is_empty() {
                continue;
            }
            // Precompute earliest target `(u_inst, u_pos)` per `(base, off_bytes/16, epoch)`
            // pair so adjacent 16 B loads stay together for `ldp q, q`.
            let mut cands: Vec<(Inst, Option<Inst>, Inst, usize)> = Vec::new();
            let mut idx_of: FxHashMap<Value, usize> = FxHashMap::default();
            for &res in &order {
                let (l_inst, l_pos, l_ep) = load_at[&res];
                if let Some(&(s_inst, s_res, s_ep)) = splat_of.get(&res)
                    && use_cnt.get(&res).copied().unwrap_or(0) == 1
                    && l_ep == s_ep
                    && let Some(&(u_inst, u_pos, u_ep)) = first_use.get(&s_res)
                    && u_inst != s_inst
                    && u_ep == l_ep
                    && u_pos >= l_pos + 4
                    && epoch_loads[l_ep] >= 3
                {
                    idx_of.insert(res, cands.len());
                    cands.push((l_inst, Some(s_inst), u_inst, u_pos));
                    continue;
                }
                let Some(&(u_inst, u_pos, u_ep)) = first_use.get(&res) else {
                    continue;
                };
                // Only sink plain loads in epochs with high vector register
                // pressure (`>= 8` 128-bit vector loads, e.g. `conv96`'s 20
                // `load.f32x4` cluster) so low-pressure scalar kernels such as
                // `conv27` are not perturbed.
                if u_inst != l_inst
                    && l_ep == u_ep
                    && u_pos >= l_pos + 8
                    && epoch_vec_loads[l_ep] >= 8
                {
                    idx_of.insert(res, cands.len());
                    cands.push((l_inst, None, u_inst, u_pos));
                }
            }
            // Pair adjacent 16 B loads `(base, off)` & `(base, off + 16)` in
            // deterministic program order so they sink together for `ldp q, q`.
            let mut by_addr: FxHashMap<(Value, i32, usize), (usize, Value)> = FxHashMap::default();
            let mut paired = vec![false; cands.len()];
            for &res in &order {
                let Some(&ci) = idx_of.get(&res) else {
                    continue;
                };
                if let Some(&(base, off, 16)) = load_addr.get(&res) {
                    let ep = load_at[&res].2;
                    by_addr.insert((base, off, ep), (ci, res));
                }
            }
            for &res in &order {
                let Some(&ci) = idx_of.get(&res) else {
                    continue;
                };
                if paired[ci] {
                    continue;
                }
                if let Some(&(base, off, 16)) = load_addr.get(&res)
                    && let Some(off16) = off.checked_add(16)
                    && let Some(&(cj, res_j)) = by_addr.get(&(base, off16, load_at[&res].2))
                    && !paired[cj]
                    && cands[ci].1.is_none()
                    && cands[cj].1.is_none()
                {
                    let min_pos = load_at[&res].1.max(load_at[&res_j].1);
                    if cands[ci].3 <= cands[cj].3
                        && cands[ci].3 > min_pos
                        && cands[ci].2 != cands[cj].0
                    {
                        cands[cj].2 = cands[ci].2;
                        cands[cj].3 = cands[ci].3;
                        paired[ci] = true;
                        paired[cj] = true;
                    } else if cands[cj].3 < cands[ci].3
                        && cands[cj].3 > min_pos
                        && cands[cj].2 != cands[ci].0
                    {
                        cands[ci].2 = cands[cj].2;
                        cands[ci].3 = cands[cj].3;
                        paired[ci] = true;
                        paired[cj] = true;
                    }
                }
            }
            for (l_inst, s_inst, u_inst, _) in cands.into_iter().rev() {
                if let Some(si) = s_inst {
                    self.func.layout.remove_inst(si);
                    self.func.layout.insert_inst(si, u_inst);
                    self.func.layout.remove_inst(l_inst);
                    self.func.layout.insert_inst(l_inst, si);
                } else {
                    self.func.layout.remove_inst(l_inst);
                    self.func.layout.insert_inst(l_inst, u_inst);
                }
            }
        }
    }

    fn step_sink(&mut self) {
        use crate::ir::{Block, BlockArg, Inst, InstructionData, Opcode, Value, ValueDef};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_STEPSINK").as_deref() == Ok("1")) {
            return;
        }
        // Every reading inst of every value, branch arguments included.
        let mut uses: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                for a in self.func.dfg.inst_values(inst) {
                    uses.entry(self.func.dfg.resolve_aliases(a)).or_default().push(inst);
                }
            }
        }
        let iconst = |func: &crate::ir::Function, v: Value| -> Option<i64> {
            let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
            match func.dfg.insts[i] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };
        let mut pos: FxHashMap<Inst, u32> = FxHashMap::default();
        let mut moves: Vec<(Inst, Inst)> = Vec::new();
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        for block in blocks {
            let Some(term) = self.func.layout.last_inst(block) else { continue };
            if self.func.dfg.block_params(block).is_empty() {
                continue;
            }
            pos.clear();
            for (k, inst) in self.func.layout.block_insts(block).enumerate() {
                pos.insert(inst, k as u32);
            }
            // The last position in `block` where the machine reads `v`
            // through `u` (`None`: past the block).
            let reach = |func: &crate::ir::Function, pos: &FxHashMap<Inst, u32>, u: Inst, v: Value| -> Option<u32> {
                let pu = *pos.get(&u)?;
                // A plain read, or `v` handed on an edge.
                let folds = match func.dfg.insts[u] {
                    InstructionData::Binary { opcode: Opcode::Imul, args } => {
                        func.dfg.resolve_aliases(args[0]) == v
                            && matches!(iconst(func, args[1]), Some(1 | 2 | 4 | 8))
                    }
                    InstructionData::Binary { opcode: Opcode::Ishl, args } => {
                        func.dfg.resolve_aliases(args[0]) == v && matches!(iconst(func, args[1]), Some(0..=3))
                    }
                    InstructionData::Binary { opcode: Opcode::Iadd, .. } => true,
                    _ => false,
                };
                if u == term {
                    // `v` passed to a successor stays live past the block.
                    return None;
                }
                if !folds {
                    return Some(pu);
                }
                // The address chain: `v * s`, then `base + v * s`, read
                // by the accesses that fold it.
                let mut last = pu;
                let r = func.dfg.first_result(u);
                for &w in uses.get(&r).map(|x| x.as_slice()).unwrap_or(&[]) {
                    let pw = *pos.get(&w)?;
                    if w == term {
                        return None;
                    }
                    last = last.max(pw);
                    if let InstructionData::Binary { opcode: Opcode::Iadd, .. } = func.dfg.insts[w] {
                        let r2 = func.dfg.first_result(w);
                        for &x in uses.get(&r2).map(|x| x.as_slice()).unwrap_or(&[]) {
                            let px = *pos.get(&x)?;
                            if x == term {
                                return None;
                            }
                            last = last.max(px);
                        }
                    }
                }
                Some(last)
            };
            for inst in self.func.layout.block_insts(block) {
                if inst == term {
                    break;
                }
                let InstructionData::Binary { opcode: Opcode::Iadd | Opcode::Isub, args } = self.func.dfg.insts[inst]
                else {
                    continue;
                };
                let p = self.func.dfg.resolve_aliases(args[0]);
                if !matches!(self.func.dfg.value_def(p), ValueDef::Param(b, _) if b == block)
                    || iconst(&self.func, args[1]).is_none()
                {
                    continue;
                }
                let s = self.func.dfg.first_result(inst);
                // `s` is carried on an edge out of the block.
                let carried = self.func.dfg.insts[term]
                    .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                    .iter()
                    .any(|bc| {
                        bc.args(&self.func.dfg.value_lists)
                            .any(|a| matches!(a, BlockArg::Value(a) if self.func.dfg.resolve_aliases(a) == s))
                    });
                if !carried {
                    continue;
                }
                let ps = pos[&inst];
                // First use of `s` in the block (the terminator at the latest).
                let Some(first) = uses[&s].iter().filter_map(|u| pos.get(u).map(|&q| (q, *u))).min() else {
                    continue;
                };
                // Last machine read of `p` other than `s` itself.
                let mut lastp = 0u32;
                let mut ok = true;
                for &u in uses.get(&p).map(|x| x.as_slice()).unwrap_or(&[]) {
                    if u == inst {
                        continue;
                    }
                    match reach(&self.func, &pos, u, p) {
                        Some(q) => lastp = lastp.max(q),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && lastp > ps && lastp < first.0 {
                    moves.push((inst, first.1));
                }
            }
            for &(inst, before) in &moves {
                self.func.layout.remove_inst(inst);
                self.func.layout.insert_inst(inst, before);
            }
            moves.clear();
        }
    }

    /// PLIRON: "last-use" scheduling.
    ///
    /// An inst `r` that lowers to a destructive two-address form
    /// (integer/fp ALU ops, rotates, shifts) can consume a source operand
    /// in place only when that operand dies at `r`. The egraph
    /// elaborator emits pure insts in DFS order over argument trees and
    /// routinely strands a shared operand's other use *after* such an
    /// `r`, forcing the register allocator to materialize a copy.
    ///
    /// For each `r`, take the operand(s) its lowering may tie to the
    /// destination (arg0; either arg when commutative) and, when one of
    /// them has uses later in the same block, move those uses — plus the
    /// pure producer chain feeding them — to just before `r`, making `r`
    /// a last use. Pure insts are freely movable upward and moving uses
    /// earlier can only shorten live ranges, so this never creates new
    /// copies elsewhere. Placed insts are frozen so cyclic operand
    /// sharing cannot oscillate; the move set and per-block budget keep
    /// the pass effectively linear.
    /// PLIRON (`PLIRON_LOAD_INTERLEAVE=1`, opt-in): intra-block pure-op
    /// interleaving across bunched side-effecting loads. Cranelift's egraph
    /// elaborator emits all side-effecting skeleton ops (such as `read_volatile`
    /// round-constant loads in unrolled SHA-512) back-to-back ahead of pure
    /// computations that only reach a later store, making dozens of load
    /// results live simultaneously across the entire block and forcing massive
    /// stack spilling.
    ///
    /// In blocks with >= 16 loads where at least one load's earliest use is
    /// separated from its load by >= 8 other pinned ops, this strictly O(N)
    /// pass anchors direct pure consumers of pinned loads at their earliest
    /// ready epoch (immediately after the latest load they depend on) and
    /// schedules all other pure ops ALAP (`min_use`) so non-load chains (like
    /// message-schedule words) and constants are never hoisted early. Every
    /// pinned/side-effecting instruction stays in its exact original order.
    fn load_interleave(&mut self) {
        use crate::inst_predicates::is_pure_for_egraph;
        use crate::ir::{Inst, ValueDef};
        use crate::FxHashMap;
        use alloc::vec;
        use alloc::vec::Vec;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_LOAD_INTERLEAVE").as_deref() != Ok("0")) {
            return;
        }

        let blocks: Vec<_> = self.func.layout.blocks().collect();
        for block in blocks {
            let insts: Vec<Inst> = self.func.layout.block_insts(block).collect();
            let n = insts.len();
            if n < 32 {
                continue;
            }
            let mut is_pinned = vec![false; n];
            let mut is_load = vec![false; n];
            let mut epoch = vec![0usize; n]; // 1..=m for pinned ops
            let mut m = 0usize;
            let mut n_loads = 0usize;
            for (k, &inst) in insts.iter().enumerate() {
                if !is_pure_for_egraph(&self.func, inst) {
                    m += 1;
                    is_pinned[k] = true;
                    epoch[k] = m;
                    let op = self.func.dfg.insts[inst].opcode();
                    if op.can_load() && !self.func.dfg.inst_results(inst).is_empty() {
                        is_load[k] = true;
                        n_loads += 1;
                    }
                }
            }
            if n_loads < 16 || m < 17 {
                continue;
            }
            // Map in-block defining Inst -> index `0..n`, and count total uses
            // of each load result. Only single-use loads (`load_uses == 1`)
            // can actually die when their consumer is interleaved immediately
            // after them; interleaving multi-use loads (like blake3's 16
            // message words reused across 7 rounds) cannot retire the load
            // and only disrupts adjacent `ldp` load pairing.
            let mut idx_of: FxHashMap<Inst, usize> =
                FxHashMap::with_capacity_and_hasher(n, Default::default());
            for (k, &inst) in insts.iter().enumerate() {
                idx_of.insert(inst, k);
            }
            let mut load_uses = vec![0u32; n];
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    for a in self.func.dfg.inst_values(inst) {
                        let a = self.func.dfg.resolve_aliases(a);
                        if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                            && let Some(&dk) = idx_of.get(&def)
                            && is_load[dk]
                        {
                            load_uses[dk] = load_uses[dk].saturating_add(1);
                        }
                    }
                }
            }
            let mut n_single_loads = 0usize;
            for k in 0..n {
                if is_load[k] {
                    if load_uses[k] == 1 {
                        n_single_loads += 1;
                    } else {
                        is_load[k] = false;
                    }
                }
            }
            if n_single_loads < 16 {
                continue;
            }
            // Check whether loads are bunched ahead of their uses: count
            // pinned ops between each load and its first in-block use.
            let mut first_use_pinned = vec![usize::MAX; n];
            let mut seen_pinned = 0usize;
            let mut bunched = false;
            for (k, &inst) in insts.iter().enumerate() {
                if is_pinned[k] {
                    seen_pinned += 1;
                }
                for a in self.func.dfg.inst_values(inst) {
                    let a = self.func.dfg.resolve_aliases(a);
                    if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                        && let Some(&dk) = idx_of.get(&def)
                        && is_load[dk]
                        && first_use_pinned[dk] == usize::MAX
                    {
                        first_use_pinned[dk] = seen_pinned;
                        if seen_pinned.saturating_sub(epoch[dk]) >= 8 {
                            bunched = true;
                        }
                    }
                }
            }
            if !bunched {
                continue;
            }

            // Forward pass: `earliest[k]` = max epoch of in-block operands
            // (`epoch[k]` for pinned ops, `0` if no in-block operand depends
            // on a pinned op). Also track `load_hop[k]` — distance (in pure
            // ops) from a pinned load at `epoch == earliest[k]` (`0` for the
            // load itself, `u8::MAX` if no operand comes from a pinned load at
            // `earliest[k]`). Anchoring pure ops within a short hop radius
            // (`<= 3`) consumes the load and retires short-lived intermediates
            // (like SHA-512's `t1_r` shared by `a'_r` and `e'_r`) in the same
            // epoch without pulling distant unrelated chains early.
            let mut earliest = vec![0usize; n];
            let mut load_hop = vec![u8::MAX; n];
            for (k, &inst) in insts.iter().enumerate() {
                if is_pinned[k] {
                    earliest[k] = epoch[k];
                    if is_load[k] {
                        load_hop[k] = 0;
                    }
                    continue;
                }
                let mut e = 0usize;
                for a in self.func.dfg.inst_values(inst) {
                    let a = self.func.dfg.resolve_aliases(a);
                    if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                        && let Some(&dk) = idx_of.get(&def)
                    {
                        e = e.max(earliest[dk]);
                    }
                }
                earliest[k] = e;
                if e > 0 {
                    let mut best_hop = u8::MAX;
                    for a in self.func.dfg.inst_values(inst) {
                        let a = self.func.dfg.resolve_aliases(a);
                        if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                            && let Some(&dk) = idx_of.get(&def)
                            && earliest[dk] == e
                            && load_hop[dk] < u8::MAX
                        {
                            best_hop = best_hop.min(load_hop[dk].saturating_add(1));
                        }
                    }
                    load_hop[k] = best_hop;
                }
            }

            // Track whether a pure inst has ONLY pinned users in this block
            // (so address/compare producers stay glued immediately before
            // their pinned consumer instead of pulling away).
            let mut has_pure_user = vec![false; n];
            let mut has_pinned_user = vec![false; n];
            for (k, &inst) in insts.iter().enumerate() {
                for a in self.func.dfg.inst_values(inst) {
                    let a = self.func.dfg.resolve_aliases(a);
                    if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                        && let Some(&dk) = idx_of.get(&def)
                    {
                        if is_pinned[k] {
                            has_pinned_user[dk] = true;
                        } else {
                            has_pure_user[dk] = true;
                        }
                    }
                }
            }

            // Backward pass: compute `target[k]` bucket in `0..=m - 1` for
            // every pure op (bucket `0` = before pinned #1; bucket `b` for
            // `1 <= b < m` = after pinned #`b` and before pinned #`b + 1`).
            // Pinned ops stay fixed at their epoch `1..=m`.
            let last_bucket = m - 1;
            let mut min_use = vec![last_bucket; n];
            let mut target = vec![last_bucket; n];
            for k in (0..n).rev() {
                let my_target = if is_pinned[k] {
                    // A pinned op #e requires its operands before epoch e,
                    // i.e. in bucket <= e - 1.
                    epoch[k] - 1
                } else {
                    let mu = min_use[k];
                    let only_pinned_users = has_pinned_user[k] && !has_pure_user[k];
                    let anchor = load_hop[k] == 1
                        || (load_hop[k] <= 3 && mu.saturating_sub(earliest[k]) <= 6);
                    let t = if anchor && !only_pinned_users {
                        earliest[k].min(mu)
                    } else {
                        mu
                    };
                    debug_assert!(t >= earliest[k] && t <= last_bucket);
                    target[k] = t;
                    t
                };
                for a in self.func.dfg.inst_values(insts[k]) {
                    let a = self.func.dfg.resolve_aliases(a);
                    if let ValueDef::Result(def, _) = self.func.dfg.value_def(a)
                        && let Some(&dk) = idx_of.get(&def)
                        && !is_pinned[dk]
                        && my_target < min_use[dk]
                    {
                        min_use[dk] = my_target;
                    }
                }
            }

            // Bucket emission: bucket 0, then (pinned #1, bucket 1), ...,
            // (pinned #m-1, bucket m-1), pinned #m (terminator).
            let mut buckets: Vec<Vec<Inst>> = vec![Vec::new(); m];
            let mut pinned_insts: Vec<Inst> = Vec::with_capacity(m);
            for (k, &inst) in insts.iter().enumerate() {
                if is_pinned[k] {
                    pinned_insts.push(inst);
                } else {
                    buckets[target[k]].push(inst);
                }
            }

            let mut new_order: Vec<Inst> = Vec::with_capacity(n);
            for b in 0..m {
                new_order.extend_from_slice(&buckets[b]);
                new_order.push(pinned_insts[b]);
            }
            debug_assert_eq!(new_order.len(), n);
            if new_order == insts {
                continue;
            }
            for &inst in &insts {
                self.func.layout.remove_inst(inst);
            }
            for &inst in &new_order {
                self.func.layout.append_inst(inst, block);
            }
        }
    }

    /// PLIRON (`PLIRON_BURR_SCHED=1`, opt-in): O(N) bottom-up register-pressure
    /// scheduler for call-free blocks whose peak in-block live FP/vector count
    /// exceeds 24. Cranelift's egraph elaborator walks multi-operand pure DAGs
    /// in fixed left-to-right DFS order, which can emit an entire message
    /// schedule (e.g. SHA-512's 64 `sha512su0`/`sha512su1` ops) up front before
    /// any round consumer runs, creating 40+ live 128-bit registers and dozens
    /// of spills and `mov.16b` copies. Reverse topological LIFO scheduling
    /// (pushing deeper-height predecessors first so shallow/leaf operands pop
    /// first) interleaves producers right before their consumers while keeping
    /// all pinned/side-effecting instructions in exact original order. Only
    /// commits when peak live vector pressure strictly decreases.
    fn burr_schedule(&mut self) -> crate::FxHashSet<crate::ir::Block> {
        use crate::inst_predicates::is_pure_for_egraph;
        use crate::ir::{Inst, Opcode, Value};
        use crate::{FxHashMap, FxHashSet};
        use alloc::vec;
        use alloc::vec::Vec;

        let mut scheduled_blocks = FxHashSet::default();
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("PLIRON_BURR_SCHED").as_deref() != Ok("0")) {
            return scheduled_blocks;
        }

        // Collect values used outside their defining block (so live-pressure
        // accounting treats escaping defs as live through block exit).
        let mut outside_used: FxHashSet<Value> = FxHashSet::default();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(inst) {
                    let v = self.func.dfg.resolve_aliases(v);
                    if let crate::ir::ValueDef::Result(di, _) = self.func.dfg.value_def(v)
                        && self.func.layout.inst_block(di) != Some(b)
                    {
                        outside_used.insert(v);
                    }
                }
            }
        }

        let is_vec_or_fp = |ty: crate::ir::Type| ty.is_vector() || ty.is_float();

        let blocks: Vec<_> = self.func.layout.blocks().collect();
        for block in blocks {
            let insts: Vec<Inst> = self.func.layout.block_insts(block).collect();
            let n = insts.len();
            if n < 48 {
                continue;
            }
            if insts
                .iter()
                .any(|&i| self.func.dfg.insts[i].opcode().is_call())
            {
                continue;
            }

            let mut def_of: FxHashMap<Value, usize> = FxHashMap::default();
            let mut is_vdef = vec![false; n];
            let mut escapes = vec![false; n];
            for (k, &inst) in insts.iter().enumerate() {
                for &r in self.func.dfg.inst_results(inst) {
                    def_of.insert(r, k);
                    if is_vec_or_fp(self.func.dfg.value_type(r)) {
                        // Exclude zero-cost vector-to-vector bitcasts from
                        // live register pressure counts.
                        let is_noop_bc = matches!(
                            self.func.dfg.insts[inst],
                            crate::ir::InstructionData::LoadNoOffset {
                                opcode: Opcode::Bitcast,
                                arg,
                                ..
                            } if is_vec_or_fp(self.func.dfg.value_type(arg))
                        );
                        if !is_noop_bc {
                            is_vdef[k] = true;
                        }
                    }
                    if outside_used.contains(&r) {
                        escapes[k] = true;
                    }
                }
            }

            // Compute peak live FP/vector count for any permutation `ord` of `0..n`.
            let peak_vec = |ord: &[usize]| -> usize {
                let mut inv = vec![0usize; n];
                for (p, &k) in ord.iter().enumerate() {
                    inv[k] = p;
                }
                let mut last_use = vec![0usize; n];
                for k in 0..n {
                    last_use[k] = if escapes[k] { n } else { inv[k] };
                }
                for (p, &k) in ord.iter().enumerate() {
                    for v in self.func.dfg.inst_values(insts[k]) {
                        let v = self.func.dfg.resolve_aliases(v);
                        if let Some(&d) = def_of.get(&v)
                            && p > last_use[d]
                        {
                            last_use[d] = p;
                        }
                    }
                }
                let mut kills = vec![0usize; n + 1];
                for k in 0..n {
                    if is_vdef[k] {
                        kills[last_use[k]] += 1;
                    }
                }
                let mut cur = 0usize;
                let mut peak = 0usize;
                for (p, &k) in ord.iter().enumerate() {
                    if is_vdef[k] {
                        cur += 1;
                        if cur > peak {
                            peak = cur;
                        }
                    }
                    cur = cur.saturating_sub(kills[p]);
                }
                peak
            };

            let orig_ord: Vec<usize> = (0..n).collect();
            let old_peak = peak_vec(&orig_ord);
            if old_peak < 24 {
                continue;
            }

            // Build in-block dependency DAG: data edges + pinned-order chain.
            // `preds[v]` lists producers of `v`; `unsched_succs[u]` counts
            // unscheduled consumers of `u`.
            let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
            let mut unsched_succs = vec![0u32; n];
            let mut height = vec![0u32; n];
            let mut prev_pinned: Option<usize> = None;

            for k in 0..n {
                let inst = insts[k];
                let pinned = k + 1 == n || !is_pure_for_egraph(&self.func, inst);
                let mut h = 0u32;
                for v in self.func.dfg.inst_values(inst) {
                    let v = self.func.dfg.resolve_aliases(v);
                    if let Some(&u) = def_of.get(&v)
                        && u < k
                        && !preds[k].contains(&u)
                    {
                        preds[k].push(u);
                        unsched_succs[u] += 1;
                        h = h.max(height[u] + 1);
                    }
                }
                if pinned {
                    if let Some(pp) = prev_pinned
                        && !preds[k].contains(&pp)
                    {
                        preds[k].push(pp);
                        unsched_succs[pp] += 1;
                        h = h.max(height[pp] + 1);
                    }
                    prev_pinned = Some(k);
                }
                height[k] = h;
            }

            // Anchor every sink `k < n - 1` (escaping or dead pure defs) to
            // the block terminator `n - 1` so the terminator is always the
            // unique bottom root and stays last in `new_order`.
            let term = n - 1;
            for k in 0..term {
                if unsched_succs[k] == 0 {
                    preds[term].push(k);
                    unsched_succs[k] = 1;
                    height[term] = height[term].max(height[k] + 1);
                }
            }

            // Bottom-up LIFO schedule starting from the unique terminator root.
            // When `u` is scheduled, push newly-ready predecessors sorted by
            // DESCENDING height (so shallow/leaf operands pop FIRST and stay
            // adjacent to `u`, while deep spine chains pop LAST).
            let mut ready: Vec<usize> = Vec::with_capacity(n);
            ready.push(term);

            let mut rev_ord: Vec<usize> = Vec::with_capacity(n);
            let mut newly: Vec<usize> = Vec::new();
            while let Some(u) = ready.pop() {
                rev_ord.push(u);
                newly.clear();
                for &p in &preds[u] {
                    unsched_succs[p] -= 1;
                    if unsched_succs[p] == 0 {
                        newly.push(p);
                    }
                }
                if newly.len() > 1 {
                    newly.sort_unstable_by(|&a, &b| height[b].cmp(&height[a]).then(a.cmp(&b)));
                }
                ready.extend_from_slice(&newly);
            }
            if rev_ord.len() != n {
                continue;
            }
            rev_ord.reverse();
            let new_peak = peak_vec(&rev_ord);
            if new_peak >= old_peak {
                continue;
            }

            let new_order: Vec<Inst> = rev_ord.into_iter().map(|k| insts[k]).collect();
            if new_order == insts {
                continue;
            }
            for &inst in &insts {
                self.func.layout.remove_inst(inst);
            }
            for &inst in &new_order {
                self.func.layout.append_inst(inst, block);
            }
            scheduled_blocks.insert(block);
        }
        scheduled_blocks
    }

    fn lastuse_schedule(&mut self, skip_blocks: &crate::FxHashSet<crate::ir::Block>) {
        use crate::inst_predicates::is_pure_for_egraph;
        use crate::ir::{Inst, Opcode, Value};
        use crate::{FxHashMap, FxHashSet};
        use alloc::vec::Vec;

        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static LUDEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var_os("PLIRON_LASTUSE").is_none_or(|v| v != "0"))
        {
            return;
        }
        let ludebug = *LUDEBUG.get_or_init(|| std::env::var_os("PLIRON_LUDEBUG").is_some());

        // Opcodes whose lowering can tie a source operand to the
        // destination register (two-address forms: add/sub/and/xor/rol/...
        // on x64 and friends). `r` must be in this set for a last use to
        // enable in-place operation.
        fn rmw(op: Opcode) -> bool {
            use Opcode::*;
            matches!(
                op,
                Iadd | Isub
                    | Imul
                    | Band
                    | Bor
                    | Bxor
                    | Ishl
                    | Ushr
                    | Sshr
                    | Rotl
                    | Rotr
                    | Fadd
                    | Fsub
                    | Fmul
                    | Fdiv
            )
        }

        // For commutative ops either source can be the tied operand; for
        // the rest only arg0 is destructive.
        fn commutative(op: Opcode) -> bool {
            use Opcode::*;
            matches!(op, Iadd | Imul | Band | Bor | Bxor | Fadd | Fmul)
        }

        // PLIRON (`PLIRON_BURR_SCHED`): AArch64 SHA crypto instructions are
        // genuinely destructive on `arg0`; never relocate one ahead of another
        // reader of its `arg0` on behalf of a three-address `Iadd`/`Bxor`.
        static PROTECT_CRYPTO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let protect_crypto = *PROTECT_CRYPTO
            .get_or_init(|| std::env::var("PLIRON_BURR_SCHED").as_deref() != Ok("0"));
        fn is_tied_crypto(op: Opcode) -> bool {
            use Opcode::*;
            matches!(
                op,
                A64Sha256h
                    | A64Sha256h2
                    | A64Sha256su0
                    | A64Sha256su1
                    | A64Sha512h
                    | A64Sha512h2
                    | A64Sha512su0
                    | A64Sha512su1
            )
        }

        // Bound on insts relocated for a single operand; keeps the pass
        // effectively linear in block size.
        const MAX_MOVE: usize = 24;

        // uses[v] = every inst that reads v, function-wide.
        let mut uses: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                for &a in self.func.dfg.inst_args(inst) {
                    uses.entry(a).or_default().push(inst);
                }
            }
        }

        let mut pos: FxHashMap<Inst, u32> = FxHashMap::default();
        let mut r_args: Vec<Value> = Vec::new();
        let mut move_set: Vec<Inst> = Vec::new();
        let mut stack: Vec<Inst> = Vec::new();
        let mut seen: FxHashSet<Inst> = FxHashSet::default();
        // call_pre[j] = number of call instructions in `order[..j]` of the
        // block currently being walked; rebuilt with `pos`. A use moved to
        // just before `r` (and the pure producers dragged with it) crosses
        // every call in between, which stretches its live range across a
        // register clobber and typically forces it into a callee-saved
        // register — worse than the copy the in-place op saves. Moves
        // across calls are refused unless `PLIRON_LUCALLX=0`.
        static NOCALLX: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let nocallx =
            *NOCALLX.get_or_init(|| std::env::var("PLIRON_LUCALLX").as_deref() != Ok("0"));
        let mut call_pre: Vec<u32> = Vec::new();
        // PLIRON_LUCARRY (default on, `=0` off): a move that would compute a block
        // parameter's next value (an edge argument into that parameter)
        // ahead of the parameter's own last read makes the two overlap,
        // and the back edge needs a copy — the in-place op the move was
        // for saves less than that (regex's varint loop: `lsr` hoisted
        // above `orr x, #0x80` cost a `mov` and a `b` per byte). Such
        // moves are refused. `carried[p]`: the arguments of every edge
        // into parameter `p`.
        static LUCARRY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Default on (with `PLIRON_DEMANDED`). `PLIRON_LUCARRY=0` restores
        // the old hoist. Cranelift reads the environment directly, so the
        // default lives here; `DEFAULT_ON` lists the name for the off switch.
        let lucarry = *LUCARRY.get_or_init(|| std::env::var("PLIRON_LUCARRY").as_deref() != Ok("0"));
        let mut carried: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
        if lucarry {
            for b in self.func.layout.blocks() {
                let Some(t) = self.func.layout.last_inst(b) else { continue };
                let dfg = &self.func.dfg;
                for bc in dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
                    let d = bc.block(&dfg.value_lists);
                    for (k, a) in bc.args(&dfg.value_lists).enumerate() {
                        if let (crate::ir::BlockArg::Value(a), Some(&p)) = (a, dfg.block_params(d).get(k)) {
                            carried.entry(p).or_default().push(a);
                        }
                    }
                }
            }
        }
        // Insts that have already been placed (as moved uses or as the
        // inst a move anchored on). A frozen inst is never relocated
        // again — this guarantees termination even when two insts share
        // operands cyclically.
        let mut frozen: FxHashSet<Inst> = FxHashSet::default();
        let blocks: Vec<_> = self.func.layout.blocks().collect();
        for block in blocks {
            if skip_blocks.contains(&block) {
                continue;
            }
            let mut order: Vec<Inst> = self.func.layout.block_insts(block).collect();
            // Bound the work on pathological blocks: at most this many
            // accepted moves per block.
            let mut budget = 128usize;
            pos.clear();
            let mut i = 0;
            while i < order.len() {
                let r = order[i];
                i += 1;
                if !rmw(self.func.dfg.insts[r].opcode()) {
                    continue;
                }
                if pos.is_empty() {
                    pos.extend(order.iter().enumerate().map(|(j, &x)| (x, j as u32)));
                    call_pre.clear();
                    call_pre.push(0);
                    for &x in &order {
                        let c =
                            call_pre[call_pre.len() - 1] + self.func.dfg.insts[x].opcode().is_call() as u32;
                        call_pre.push(c);
                    }
                }
                let op = self.func.dfg.insts[r].opcode();
                r_args.clear();
                r_args.extend_from_slice(self.func.dfg.inst_args(r));
                // Candidate operands that lowering could tie to `r`'s
                // destination: arg0 always, arg1 too when commutative.
                let ncand = if commutative(op) && r_args.len() > 1 {
                    2
                } else {
                    1
                };
                'cand: for k in 0..ncand {
                    let v = r_args[k];
                    let Some(us) = uses.get(&v) else {
                        if k == 0 {
                            break 'cand;
                        }
                        continue;
                    };
                    // `v` can only die at `r` if all of its uses are in
                    // this block. If it already has no use after `r`, `r`
                    // is fine as-is — stop (the candidate is satisfied).
                    stack.clear();
                    for &u in us {
                        match pos.get(&u) {
                            Some(&p) if p as usize >= i => {
                                if nocallx && call_pre[p as usize] != call_pre[i] {
                                    continue 'cand;
                                }
                                stack.push(u);
                            }
                            Some(_) => {}
                            None => continue 'cand,
                        }
                    }
                    if stack.is_empty() {
                        break 'cand;
                    }
                    // Try to make `r` the last use of `v`: move every
                    // later use, plus the pure producer chain feeding
                    // them that sits after `r`, to just before `r`.
                    move_set.clear();
                    seen.clear();
                    let mut ok = budget > 0 && !frozen.contains(&r);
                    while ok && let Some(u) = stack.pop() {
                        if u == r
                            || frozen.contains(&u)
                            || !is_pure_for_egraph(&self.func, u)
                            || (protect_crypto && is_tied_crypto(self.func.dfg.insts[u].opcode()))
                        {
                            ok = false;
                            break;
                        }
                        if !seen.insert(u) {
                            continue;
                        }
                        move_set.push(u);
                        if move_set.len() > MAX_MOVE {
                            ok = false;
                            break;
                        }
                        for &a in self.func.dfg.inst_args(u) {
                            if let Some(p) = self.func.dfg.value_def(a).inst() {
                                if p == r {
                                    ok = false;
                                    break;
                                }
                                if pos.get(&p).is_some_and(|&pp| pp as usize >= i) {
                                    stack.push(p);
                                }
                            }
                        }
                    }
                    stack.clear();
                    // Any parameter `r` reads (not only `v`: the chain
                    // dragged along for a constant operand can hold it).
                    if ok
                        && lucarry
                        && r_args.iter().any(|p| {
                            carried.get(p).is_some_and(|next| {
                                move_set.iter().any(|&u| {
                                    self.func.dfg.inst_results(u).iter().any(|res| next.contains(res))
                                })
                            })
                        })
                    {
                        ok = false;
                    }
                    if !ok {
                        continue;
                    }
                    // Emit `move_set` in original order, just before `r`.
                    budget -= 1;
                    if ludebug {
                        eprintln!("lastuse: move {:?} before {}", move_set, r);
                    }
                    frozen.extend(move_set.iter().copied());
                    frozen.insert(r);
                    move_set.sort_by_key(|u| pos[u]);
                    for u in move_set.iter() {
                        self.func.layout.remove_inst(*u);
                        self.func.layout.insert_inst(*u, r);
                    }
                    // Keep `order`/`pos` consistent: `r` keeps its index
                    // (all moved insts came from after it), then reinsert
                    // the moved insts ahead of it and rescan them.
                    order.retain(|u| !seen.contains(u));
                    let ri = order.iter().position(|&x| x == r).unwrap();
                    for (k, &u) in move_set.iter().enumerate() {
                        order.insert(ri + k, u);
                    }
                    pos.clear();
                    pos.extend(order.iter().enumerate().map(|(j, &x)| (x, j as u32)));
                    if nocallx {
                        call_pre.clear();
                        call_pre.push(0);
                        for &x in &order {
                            let c = call_pre[call_pre.len() - 1]
                                + self.func.dfg.insts[x].opcode().is_call() as u32;
                            call_pre.push(c);
                        }
                    }
                    i = ri;
                    break 'cand;
                }
            }
        }
    }

    /// PLIRON (`PLIRON_LATCH_EQ_SHIFT`, default on, `=0` off): when a block
    /// computes `v_next = iadd(x, K)` (or `isub(x, K)`) and also compares
    /// `icmp eq/ne(x, C)`, and those two instructions are `x`'s ONLY uses in
    /// the entire function, rewrite the equality compare to `icmp eq/ne(v_next,
    /// C ± K)`. Modulo `2^W` addition by a constant is a bijection so `Equal`
    /// and `NotEqual` are bit-exact, while `x` now dies at `v_next` — enabling
    /// in-place two-address `add`/`sub`, eliminating backedge register copies
    /// (`miniz_oxide` `compress_inner` 3-probe latch), and fusing `C ± K == 0`
    /// countdowns into flag-setting `sub + jnz`.
    fn latch_eq_shift(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::condcodes::IntCC;
        use crate::ir::{Block, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef};
        use crate::FxHashMap;
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_LATCH_EQ_SHIFT").as_deref() != Ok("0")) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();

        let mut reducible_loop: SecondaryMap<crate::loop_analysis::Loop, bool> =
            SecondaryMap::with_default(true);
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            let mut opt_lp = self.loop_analysis.innermost_loop(b);
            while let Some(lp) = opt_lp {
                let h = self.loop_analysis.loop_header(lp);
                if b != h && !self.domtree.block_dominates(h, b) {
                    reducible_loop[lp] = false;
                }
                opt_lp = self.loop_analysis.loop_parent(lp);
            }
        }

        let mut global_uses: SecondaryMap<Value, u8> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        let mut use_blocks: SecondaryMap<Value, smallvec::SmallVec<[Block; 4]>> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    global_uses[v] = global_uses[v].saturating_add(1).min(9);
                    if global_uses[v] <= 8 && !use_blocks[v].contains(&b) {
                        use_blocks[v].push(b);
                    }
                }
            }
        }

        let iconst_bits = |f: &crate::ir::Function, v: Value| -> Option<(Inst, u64)> {
            let v = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some((di, imm.bits() as u64)),
                _ => None,
            }
        };

        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        for b in blocks {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
            if insts.len() < 2 {
                continue;
            }
            let mut block_uses: FxHashMap<Value, u8> = FxHashMap::default();
            for &inst in &insts {
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    let e = block_uses.entry(rv).or_insert(0);
                    *e = e.saturating_add(1).min(3);
                }
            }
            let term = *insts.last().unwrap();
            let mut succs: smallvec::SmallVec<[Block; 4]> = smallvec::SmallVec::new();
            for bc in self.func.dfg.insts[term]
                .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
            {
                let tb = bc.block(&self.func.dfg.value_lists);
                if !succs.contains(&tb) {
                    succs.push(tb);
                }
            }

            let dead_on_exit = |f: &crate::ir::Function,
                                dt: &crate::dominator_tree::DominatorTree,
                                la: &crate::loop_analysis::LoopAnalysis,
                                bus: &FxHashMap<Value, u8>,
                                x: Value|
             -> bool {
                if bus.get(&x).copied() != Some(2) || global_uses[x] > 8 {
                    return false;
                }
                if global_uses[x] == 2 || succs.is_empty() {
                    return true;
                }
                let db = match f.dfg.value_def(x) {
                    ValueDef::Param(pb, _) => pb,
                    ValueDef::Result(di, _) => match f.layout.inst_block(di) {
                        Some(pb) => pb,
                        None => return false,
                    },
                    ValueDef::Union(..) => return false,
                };
                for &ub in &use_blocks[x] {
                    if ub == b {
                        continue;
                    }
                    for &s in &succs {
                        if s == db || !dt.block_dominates(db, s) {
                            continue;
                        }
                        let mut separated = false;
                        let mut opt_lp = la.innermost_loop(db);
                        while let Some(lp) = opt_lp {
                            if reducible_loop[lp]
                                && la.is_in_loop(ub, lp)
                                && !la.is_in_loop(s, lp)
                            {
                                separated = true;
                                break;
                            }
                            opt_lp = la.loop_parent(lp);
                        }
                        if !separated {
                            return false;
                        }
                    }
                }
                true
            };

            let mut cmps_by_x: FxHashMap<Value, (Inst, usize, IntCC, u64)> = FxHashMap::default();
            for (idx, &inst) in insts.iter().enumerate() {
                let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc @ (IntCC::Equal | IntCC::NotEqual),
                    args: [ca, cb],
                } = self.func.dfg.insts[inst]
                else {
                    continue;
                };
                let ra = self.func.dfg.resolve_aliases(ca);
                let rb = self.func.dfg.resolve_aliases(cb);
                if ra == rb {
                    continue;
                }
                if dead_on_exit(
                    &self.func,
                    &self.domtree,
                    &self.loop_analysis,
                    &block_uses,
                    ra,
                ) && let Some((_, c_bits)) = iconst_bits(&self.func, rb)
                {
                    cmps_by_x.entry(ra).or_insert((inst, idx, cc, c_bits));
                } else if dead_on_exit(
                    &self.func,
                    &self.domtree,
                    &self.loop_analysis,
                    &block_uses,
                    rb,
                ) && let Some((_, c_bits)) = iconst_bits(&self.func, ra)
                {
                    cmps_by_x.entry(rb).or_insert((inst, idx, cc, c_bits));
                }
            }
            if cmps_by_x.is_empty() {
                continue;
            }

            let pos_map: FxHashMap<Inst, usize> =
                insts.iter().copied().enumerate().map(|(i, inst)| (inst, i)).collect();

            for (next_idx, &next_inst) in insts.iter().enumerate() {
                if self.func.dfg.inst_results(next_inst).len() != 1 {
                    continue;
                }
                let InstructionData::Binary {
                    opcode: op @ (Opcode::Iadd | Opcode::Isub),
                    args: [na, nb],
                } = self.func.dfg.insts[next_inst]
                else {
                    continue;
                };
                let rna = self.func.dfg.resolve_aliases(na);
                let rnb = self.func.dfg.resolve_aliases(nb);
                if rna == rnb {
                    continue;
                }
                let Some((x, k_inst, k_bits, is_sub)) = (if cmps_by_x.contains_key(&rna)
                    && block_uses.get(&rna).copied() == Some(2)
                    && let Some((ki, kb)) = iconst_bits(&self.func, rnb)
                {
                    Some((rna, ki, kb, op == Opcode::Isub))
                } else if op == Opcode::Iadd
                    && cmps_by_x.contains_key(&rnb)
                    && block_uses.get(&rnb).copied() == Some(2)
                    && let Some((ki, kb)) = iconst_bits(&self.func, rna)
                {
                    Some((rnb, ki, kb, false))
                } else {
                    None
                }) else {
                    continue;
                };

                let ty = self.func.dfg.value_type(x);
                if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                    continue;
                }
                let mask = if ty.bits() == 64 {
                    u64::MAX
                } else {
                    (1u64 << ty.bits()) - 1
                };
                if (k_bits & mask) == 0 {
                    continue;
                }
                let Some(&(cmp_inst, cmp_idx, cc, c_bits)) = cmps_by_x.get(&x) else {
                    continue;
                };
                if cmp_inst == next_inst {
                    continue;
                }
                let v_next = self.func.dfg.first_result(next_inst);
                if cmp_idx < next_idx {
                    if let Some(&k_pos) = pos_map.get(&k_inst)
                        && k_pos > cmp_idx
                    {
                        self.func.layout.remove_inst(k_inst);
                        self.func.layout.insert_inst(k_inst, cmp_inst);
                    }
                    self.func.layout.remove_inst(next_inst);
                    self.func.layout.insert_inst(next_inst, cmp_inst);
                }
                let new_c = if is_sub {
                    c_bits.wrapping_sub(k_bits) & mask
                } else {
                    c_bits.wrapping_add(k_bits) & mask
                };
                let v_new_c = FuncCursor::new(&mut self.func)
                    .at_inst(cmp_inst)
                    .ins()
                    .iconst(ty, new_c as i64);
                self.func.dfg.insts[cmp_inst] = InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc,
                    args: [v_next, v_new_c],
                };
                block_uses.insert(x, 1);
                let vn_e = block_uses.entry(v_next).or_insert(0);
                *vn_e = vn_e.saturating_add(1).min(3);
                cmps_by_x.remove(&x);
            }
        }
    }

    /// PLIRON (`PLIRON_LATCH_EQ_INV`, default on since 2026-12-26, `=0` off):
    /// shift a loop-header pre-bump equality compare `icmp eq/ne(x, end)` to
    /// `icmp eq/ne(x ± K, end ± K)` when `x` is bumped by constant `K` in the
    /// header, all other uses of `x` in the header precede both the bump and
    /// the compare (e.g. a load `[x]` before `x_next = iadd(x, K)`), `x` is
    /// dead on exit, and `end` is loop-invariant (either a dominating value
    /// outside the loop, a constant, or a loop-invariant header parameter
    /// whose only other uses are self-passing back-edges). Modular `2^W`
    /// addition/subtraction by a constant is a bijection so `Equal`/`NotEqual`
    /// are bit-exact with no overflow assumptions, while `x` now dies at
    /// `x ± K` — exposing AArch64 post-index `ldr [x], #K` and eliminating the
    /// back-edge pointer copy.
    fn latch_eq_inv(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::condcodes::IntCC;
        use crate::ir::{
            Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
            ValueDef,
        };
        use crate::{FxHashMap, FxHashSet};
        use cranelift_entity::SecondaryMap;
        use smallvec::SmallVec;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_LATCH_EQ_INV").as_deref() != Ok("0")) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();

        let mut reducible_loop: SecondaryMap<crate::loop_analysis::Loop, bool> =
            SecondaryMap::with_default(true);
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            let mut opt_lp = self.loop_analysis.innermost_loop(b);
            while let Some(lp) = opt_lp {
                let h = self.loop_analysis.loop_header(lp);
                if b != h && !self.domtree.block_dominates(h, b) {
                    reducible_loop[lp] = false;
                }
                opt_lp = self.loop_analysis.loop_parent(lp);
            }
        }

        let mut global_uses: SecondaryMap<Value, u16> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        let mut use_blocks: SecondaryMap<Value, SmallVec<[Block; 4]>> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    global_uses[v] = global_uses[v].saturating_add(1).min(65);
                    if global_uses[v] <= 32 && !use_blocks[v].contains(&b) {
                        use_blocks[v].push(b);
                    }
                }
            }
        }

        let iconst_bits = |f: &crate::ir::Function, v: Value| -> Option<(Inst, u64)> {
            let v = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some((di, imm.bits() as u64)),
                _ => None,
            }
        };

        let emit_shifted = |f: &mut crate::ir::Function,
                            before: Inst,
                            place_b: Block,
                            val: Value,
                            k_bits: u64,
                            is_sub: bool,
                            ty: Type,
                            mask: u64,
                            guses: &mut SecondaryMap<Value, u16>,
                            ublks: &mut SecondaryMap<Value, SmallVec<[Block; 4]>>|
         -> Value {
            let val = f.dfg.resolve_aliases(val);
            let delta = if is_sub {
                0u64.wrapping_sub(k_bits)
            } else {
                k_bits
            } & mask;
            // Fold `iadd/isub(base, iconst c) ± k` when `val` is defined in
            // `place_b` (so `base` is guaranteed to dominate `before`).
            if let Some(di) = f.dfg.value_def(val).inst() {
                match f.dfg.insts[di] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => {
                        let new_c = (imm.bits() as u64).wrapping_add(delta) & mask;
                        return FuncCursor::new(f)
                            .at_inst(before)
                            .ins()
                            .iconst(ty, new_c as i64);
                    }
                    InstructionData::Binary {
                        opcode: op @ (Opcode::Iadd | Opcode::Isub),
                        args: [a, b],
                    } if f.layout.inst_block(di) == Some(place_b) => {
                        let ra = f.dfg.resolve_aliases(a);
                        let rb = f.dfg.resolve_aliases(b);
                        let folded = if let Some((_, cb)) = iconst_bits(f, rb) {
                            let new_off = if op == Opcode::Isub {
                                delta.wrapping_sub(cb) & mask
                            } else {
                                cb.wrapping_add(delta) & mask
                            };
                            Some((ra, new_off))
                        } else if op == Opcode::Iadd
                            && let Some((_, ca)) = iconst_bits(f, ra)
                        {
                            Some((rb, ca.wrapping_add(delta) & mask))
                        } else {
                            None
                        };
                        if let Some((base, new_off)) = folded {
                            if new_off == 0 {
                                return base;
                            }
                            guses[base] = guses[base].saturating_add(1).min(65);
                            if !ublks[base].contains(&place_b) {
                                ublks[base].push(place_b);
                            }
                            let mut cur = FuncCursor::new(f).at_inst(before);
                            let vc = cur.ins().iconst(ty, new_off as i64);
                            return cur.ins().iadd(base, vc);
                        }
                    }
                    _ => {}
                }
            }
            guses[val] = guses[val].saturating_add(1).min(65);
            if !ublks[val].contains(&place_b) {
                ublks[val].push(place_b);
            }
            let mut cur = FuncCursor::new(f).at_inst(before);
            let vc = cur.ins().iconst(ty, k_bits as i64);
            if is_sub {
                cur.ins().isub(val, vc)
            } else {
                cur.ins().iadd(val, vc)
            }
        };

        let mut mutated: FxHashSet<Value> = FxHashSet::default();
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        for b in blocks {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            let Some(lp) = self.loop_analysis.innermost_loop(b) else {
                continue;
            };
            if !reducible_loop[lp] || self.loop_analysis.loop_header(lp) != b {
                continue;
            }
            let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
            if insts.len() < 2 {
                continue;
            }
            let mut uses_in_b: FxHashMap<Value, SmallVec<[usize; 4]>> = FxHashMap::default();
            let mut pos_map: FxHashMap<Inst, usize> = FxHashMap::default();
            for (idx, &inst) in insts.iter().enumerate() {
                pos_map.insert(inst, idx);
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    uses_in_b.entry(rv).or_default().push(idx);
                }
            }
            let term = *insts.last().unwrap();
            let mut succs: SmallVec<[Block; 4]> = SmallVec::new();
            for bc in self.func.dfg.insts[term]
                .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
            {
                let tb = bc.block(&self.func.dfg.value_lists);
                if !succs.contains(&tb) {
                    succs.push(tb);
                }
            }

            // Collect candidate constant-step bumps `v_next = iadd/isub(x, K)`
            // of header parameters `x` in `b`.
            let mut bumps_by_x: FxHashMap<Value, (Inst, usize, Inst, u64, bool)> =
                FxHashMap::default();
            for (next_idx, &next_inst) in insts.iter().enumerate() {
                if self.func.dfg.inst_results(next_inst).len() != 1 {
                    continue;
                }
                let InstructionData::Binary {
                    opcode: op @ (Opcode::Iadd | Opcode::Isub),
                    args: [na, nb],
                } = self.func.dfg.insts[next_inst]
                else {
                    continue;
                };
                let rna = self.func.dfg.resolve_aliases(na);
                let rnb = self.func.dfg.resolve_aliases(nb);
                if rna == rnb {
                    continue;
                }
                let cand = if matches!(self.func.dfg.value_def(rna), ValueDef::Param(pb, _) if pb == b)
                    && let Some((ki, kb)) = iconst_bits(&self.func, rnb)
                {
                    Some((rna, ki, kb, op == Opcode::Isub))
                } else if op == Opcode::Iadd
                    && matches!(self.func.dfg.value_def(rnb), ValueDef::Param(pb, _) if pb == b)
                    && let Some((ki, kb)) = iconst_bits(&self.func, rna)
                {
                    Some((rnb, ki, kb, false))
                } else {
                    None
                };
                let Some((x, ki, kb, is_sub)) = cand else {
                    continue;
                };
                let ty = self.func.dfg.value_type(x);
                if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                    continue;
                }
                let mask = if ty.bits() == 64 {
                    u64::MAX
                } else {
                    (1u64 << ty.bits()) - 1
                };
                if (kb & mask) == 0 {
                    continue;
                }
                bumps_by_x
                    .entry(x)
                    .or_insert((next_inst, next_idx, ki, kb, is_sub));
            }
            if bumps_by_x.is_empty() {
                continue;
            }

            let dead_on_exit = |f: &crate::ir::Function,
                                dt: &crate::dominator_tree::DominatorTree,
                                la: &crate::loop_analysis::LoopAnalysis,
                                guses: &SecondaryMap<Value, u16>,
                                ublks: &SecondaryMap<Value, SmallVec<[Block; 4]>>,
                                x: Value,
                                local_count: usize|
             -> bool {
                if (guses[x] as usize) == local_count || succs.is_empty() {
                    return true;
                }
                if guses[x] > 32 {
                    return false;
                }
                let ValueDef::Param(db, _) = f.dfg.value_def(x) else {
                    return false;
                };
                for &ub in &ublks[x] {
                    if ub == b {
                        continue;
                    }
                    for &s in &succs {
                        if s == db || !dt.block_dominates(db, s) {
                            continue;
                        }
                        let mut separated = false;
                        let mut opt_lp = la.innermost_loop(db);
                        while let Some(l) = opt_lp {
                            if reducible_loop[l]
                                && la.is_in_loop(ub, l)
                                && !la.is_in_loop(s, l)
                            {
                                separated = true;
                                break;
                            }
                            opt_lp = la.loop_parent(l);
                        }
                        if !separated {
                            return false;
                        }
                    }
                }
                true
            };

            let mut moved_insts = false;
            for (cmp_idx, &cmp_inst) in insts.iter().enumerate() {
                if moved_insts {
                    break;
                }
                let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc @ (IntCC::Equal | IntCC::NotEqual),
                    args: [ca, cb],
                } = self.func.dfg.insts[cmp_inst]
                else {
                    continue;
                };
                let ra = self.func.dfg.resolve_aliases(ca);
                let rb = self.func.dfg.resolve_aliases(cb);
                if ra == rb {
                    continue;
                }
                let pair = if bumps_by_x.contains_key(&ra) && !mutated.contains(&ra) && !mutated.contains(&rb) {
                    Some((ra, rb))
                } else if bumps_by_x.contains_key(&rb) && !mutated.contains(&rb) && !mutated.contains(&ra) {
                    Some((rb, ra))
                } else {
                    None
                };
                let Some((x, end)) = pair else {
                    continue;
                };
                let Some(&(next_inst, next_idx, k_inst, k_bits, is_sub)) = bumps_by_x.get(&x) else {
                    continue;
                };
                if cmp_inst == next_inst {
                    continue;
                }
                let Some(u_list) = uses_in_b.get(&x) else {
                    continue;
                };
                // Every use of `x` in `b` other than `cmp_inst` and `next_inst`
                // must precede both so `x` dies at `next_inst` once rewritten.
                let cutoff = next_idx.min(cmp_idx);
                let mut cmp_hits = 0usize;
                let mut next_hits = 0usize;
                let mut order_ok = true;
                for &u in u_list {
                    if u == cmp_idx {
                        cmp_hits += 1;
                    } else if u == next_idx {
                        next_hits += 1;
                    } else if u >= cutoff {
                        order_ok = false;
                        break;
                    }
                }
                if !order_ok || cmp_hits != 1 || next_hits != 1 {
                    continue;
                }
                if !dead_on_exit(
                    &self.func,
                    &self.domtree,
                    &self.loop_analysis,
                    &global_uses,
                    &use_blocks,
                    x,
                    u_list.len(),
                ) {
                    continue;
                }
                let ty = self.func.dfg.value_type(x);
                let mask = if ty.bits() == 64 {
                    u64::MAX
                } else {
                    (1u64 << ty.bits()) - 1
                };
                let v_next = self.func.dfg.first_result(next_inst);

                // Classify `end`: constant, dominating value outside `lp`, or
                // loop-invariant header parameter of `b`.
                enum EndPlan {
                    Const(u64),
                    Dom(Block),
                    HeaderParam(usize, SmallVec<[Block; 4]>),
                }
                let plan = if let Some((_, c_bits)) = iconst_bits(&self.func, end) {
                    Some(EndPlan::Const(c_bits))
                } else {
                    match self.func.dfg.value_def(end) {
                        ValueDef::Param(pb, end_pidx) if pb == b => {
                            let mut entry_preds: SmallVec<[Block; 4]> = SmallVec::new();
                            let mut backedge_uses = 0usize;
                            let mut ok = true;
                            for pred in self.cfg.pred_iter(b) {
                                let pb_src = pred.block;
                                if !self.domtree.is_reachable(pb_src) {
                                    continue;
                                }
                                let Some(pterm) = self.func.layout.last_inst(pb_src) else {
                                    ok = false;
                                    break;
                                };
                                if !matches!(
                                    self.func.dfg.insts[pterm].opcode(),
                                    Opcode::Jump | Opcode::Brif
                                ) {
                                    ok = false;
                                    break;
                                }
                                let in_lp = self.loop_analysis.is_in_loop(pb_src, lp);
                                for bc in self.func.dfg.insts[pterm].branch_destination(
                                    &self.func.dfg.jump_tables,
                                    &self.func.dfg.exception_tables,
                                ) {
                                    if bc.block(&self.func.dfg.value_lists) != b {
                                        continue;
                                    }
                                    match bc.args(&self.func.dfg.value_lists).nth(end_pidx) {
                                        Some(BlockArg::Value(v)) => {
                                            if in_lp {
                                                if self.func.dfg.resolve_aliases(v) != end {
                                                    ok = false;
                                                    break;
                                                }
                                                backedge_uses += 1;
                                            }
                                        }
                                        _ => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if !ok {
                                    break;
                                }
                                if !in_lp && !entry_preds.contains(&pb_src) {
                                    entry_preds.push(pb_src);
                                }
                            }
                            if ok
                                && !entry_preds.is_empty()
                                && (global_uses[end] as usize) == 1 + backedge_uses
                            {
                                Some(EndPlan::HeaderParam(end_pidx, entry_preds))
                            } else {
                                None
                            }
                        }
                        def => {
                            let end_b = match def {
                                ValueDef::Param(pb, _) => Some(pb),
                                ValueDef::Result(di, _) => self.func.layout.inst_block(di),
                                ValueDef::Union(..) => None,
                            };
                            if let Some(end_b) = end_b
                                && !self.loop_analysis.is_in_loop(end_b, lp)
                                && self.domtree.block_dominates(end_b, b)
                            {
                                let mut entry_preds: SmallVec<[Block; 4]> = SmallVec::new();
                                for pred in self.cfg.pred_iter(b) {
                                    if self.domtree.is_reachable(pred.block)
                                        && !self.loop_analysis.is_in_loop(pred.block, lp)
                                        && !entry_preds.contains(&pred.block)
                                    {
                                        entry_preds.push(pred.block);
                                    }
                                }
                                let place_b = if entry_preds.len() == 1
                                    && self.domtree.block_dominates(end_b, entry_preds[0])
                                {
                                    Some(entry_preds[0])
                                } else {
                                    self.domtree.idom(b).filter(|&id| {
                                        !self.loop_analysis.is_in_loop(id, lp)
                                            && self.domtree.block_dominates(end_b, id)
                                    })
                                };
                                place_b.and_then(|pb| {
                                    let pterm = self.func.layout.last_inst(pb)?;
                                    matches!(
                                        self.func.dfg.insts[pterm].opcode(),
                                        Opcode::Jump | Opcode::Brif | Opcode::BrTable
                                    )
                                    .then_some(EndPlan::Dom(pb))
                                })
                            } else {
                                None
                            }
                        }
                    }
                };
                let Some(plan) = plan else {
                    continue;
                };

                if cmp_idx < next_idx {
                    if let Some(&k_pos) = pos_map.get(&k_inst)
                        && k_pos > cmp_idx
                    {
                        self.func.layout.remove_inst(k_inst);
                        self.func.layout.insert_inst(k_inst, cmp_inst);
                    }
                    self.func.layout.remove_inst(next_inst);
                    self.func.layout.insert_inst(next_inst, cmp_inst);
                    moved_insts = true;
                }

                let new_rhs = match plan {
                    EndPlan::Const(c_bits) => {
                        let new_c = if is_sub {
                            c_bits.wrapping_sub(k_bits) & mask
                        } else {
                            c_bits.wrapping_add(k_bits) & mask
                        };
                        FuncCursor::new(&mut self.func)
                            .at_inst(cmp_inst)
                            .ins()
                            .iconst(ty, new_c as i64)
                    }
                    EndPlan::Dom(place_b) => {
                        let pterm = self.func.layout.last_inst(place_b).unwrap();
                        emit_shifted(
                            &mut self.func,
                            pterm,
                            place_b,
                            end,
                            k_bits,
                            is_sub,
                            ty,
                            mask,
                            &mut global_uses,
                            &mut use_blocks,
                        )
                    }
                    EndPlan::HeaderParam(end_pidx, entry_preds) => {
                        for pre in entry_preds {
                            let pterm = self.func.layout.last_inst(pre).unwrap();
                            match self.func.dfg.insts[pterm] {
                                InstructionData::Jump {
                                    opcode,
                                    destination,
                                } => {
                                    if destination.block(&self.func.dfg.value_lists) == b {
                                        let mut new_args: Vec<BlockArg> =
                                            destination.args(&self.func.dfg.value_lists).collect();
                                        if let BlockArg::Value(arg_in) = new_args[end_pidx] {
                                            let shifted = emit_shifted(
                                                &mut self.func,
                                                pterm,
                                                pre,
                                                arg_in,
                                                k_bits,
                                                is_sub,
                                                ty,
                                                mask,
                                                &mut global_uses,
                                                &mut use_blocks,
                                            );
                                            new_args[end_pidx] = BlockArg::Value(shifted);
                                            let nb = BlockCall::new(
                                                b,
                                                new_args.into_iter(),
                                                &mut self.func.dfg.value_lists,
                                            );
                                            self.func.dfg.insts[pterm] = InstructionData::Jump {
                                                opcode,
                                                destination: nb,
                                            };
                                        }
                                    }
                                }
                                InstructionData::Brif {
                                    opcode,
                                    arg,
                                    mut blocks,
                                } => {
                                    let mut changed = false;
                                    for slot in &mut blocks {
                                        if slot.block(&self.func.dfg.value_lists) == b {
                                            let mut new_args: Vec<BlockArg> =
                                                slot.args(&self.func.dfg.value_lists).collect();
                                            if let BlockArg::Value(arg_in) = new_args[end_pidx] {
                                                let shifted = emit_shifted(
                                                    &mut self.func,
                                                    pterm,
                                                    pre,
                                                    arg_in,
                                                    k_bits,
                                                    is_sub,
                                                    ty,
                                                    mask,
                                                    &mut global_uses,
                                                    &mut use_blocks,
                                                );
                                                new_args[end_pidx] = BlockArg::Value(shifted);
                                                *slot = BlockCall::new(
                                                    b,
                                                    new_args.into_iter(),
                                                    &mut self.func.dfg.value_lists,
                                                );
                                                changed = true;
                                            }
                                        }
                                    }
                                    if changed {
                                        self.func.dfg.insts[pterm] = InstructionData::Brif {
                                            opcode,
                                            arg,
                                            blocks,
                                        };
                                    }
                                }
                                _ => {}
                            }
                        }
                        end
                    }
                };

                self.func.dfg.insts[cmp_inst] = InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc,
                    args: [v_next, new_rhs],
                };
                mutated.insert(x);
                mutated.insert(end);
                mutated.insert(v_next);
                bumps_by_x.remove(&x);
            }
        }
    }

    /// PLIRON (`PLIRON_GUARD_HOIST`, default on, `=0` off): hoist a
    /// loop-invariant exit guard out of a pure/`load notrap` loop-entry guard
    /// chain when every preceding guard in the chain exits to the exact same
    /// outside block with identical loop-invariant arguments
    /// (e.g. `cmp $0x103, %r11; jae exit` in `miniz_oxide` `compress_inner`'s
    /// 3-probe loop header chain).
    fn guard_hoist(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_GUARD_HOIST").as_deref() != Ok("0")) {
            return;
        }
        if self.func.layout.num_blocks() < 3 {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();
        if self.loop_analysis.loops().next().is_none() {
            return;
        }

        fn pure_nonload(f: &crate::ir::Function, i: Inst) -> bool {
            let op = f.dfg.insts[i].opcode();
            f.dfg.inst_results(i).len() == 1
                && !op.is_call()
                && !op.is_branch()
                && !op.is_terminator()
                && !op.can_load()
                && !op.can_store()
                && !op.other_side_effects()
                && !op.can_trap()
        }

        fn side_effect_free_guard_inst(f: &crate::ir::Function, i: Inst) -> bool {
            match f.dfg.insts[i] {
                InstructionData::Load { flags, .. } => f.dfg.mem_flags[flags].notrap(),
                _ => {
                    let op = f.dfg.insts[i].opcode();
                    !op.is_call()
                        && !op.is_branch()
                        && !op.is_terminator()
                        && !op.can_load()
                        && !op.can_store()
                        && !op.other_side_effects()
                        && !op.can_trap()
                }
            }
        }

        fn dom_pre(
            f: &crate::ir::Function,
            dt: &crate::dominator_tree::DominatorTree,
            h: Block,
            pre: Block,
            v: Value,
        ) -> bool {
            let v = f.dfg.resolve_aliases(v);
            let db = match f.dfg.value_def(v) {
                ValueDef::Param(pb, _) => pb,
                ValueDef::Result(di, _) => match f.layout.inst_block(di) {
                    Some(b) => b,
                    None => return false,
                },
                ValueDef::Union(..) => return false,
            };
            db != h && dt.block_dominates(db, h) && dt.block_dominates(db, pre)
        }

        fn collect_clonable_cond(
            f: &crate::ir::Function,
            dt: &crate::dominator_tree::DominatorTree,
            h: Block,
            pre: Block,
            v: Value,
            out: &mut Vec<Inst>,
            depth: u8,
        ) -> bool {
            let v = f.dfg.resolve_aliases(v);
            if dom_pre(f, dt, h, pre, v) {
                return true;
            }
            if depth == 0 {
                return false;
            }
            let ValueDef::Result(di, 0) = f.dfg.value_def(v) else {
                return false;
            };
            if f.layout.inst_block(di).is_none() || !pure_nonload(f, di) {
                return false;
            }
            for arg in f.dfg.inst_values(di) {
                if !collect_clonable_cond(f, dt, h, pre, arg, out, depth - 1) {
                    return false;
                }
            }
            if !out.contains(&di) {
                out.push(di);
            }
            true
        }

        fn compute_guard_dom_info(
            f: &crate::ir::Function,
            dt: &crate::dominator_tree::DominatorTree,
            la: &crate::loop_analysis::LoopAnalysis,
        ) -> (
            cranelift_entity::SecondaryMap<crate::loop_analysis::Loop, bool>,
            cranelift_entity::SecondaryMap<Block, smallvec::SmallVec<[Block; 8]>>,
            cranelift_entity::SecondaryMap<Block, bool>,
        ) {
            let mut reducible = cranelift_entity::SecondaryMap::with_default(true);
            for b in f.layout.blocks() {
                if !dt.is_reachable(b) {
                    continue;
                }
                let mut opt_lp = la.innermost_loop(b);
                while let Some(lp) = opt_lp {
                    let h = la.loop_header(lp);
                    if b != h && !dt.block_dominates(h, b) {
                        reducible[lp] = false;
                    }
                    opt_lp = la.loop_parent(lp);
                }
            }
            let mut def_use_blocks: cranelift_entity::SecondaryMap<
                Block,
                smallvec::SmallVec<[Block; 8]>,
            > = cranelift_entity::SecondaryMap::with_capacity(f.dfg.num_blocks());
            let mut def_overflow = cranelift_entity::SecondaryMap::with_default(false);
            for ub in f.layout.blocks() {
                if !dt.is_reachable(ub) {
                    continue;
                }
                for ui in f.layout.block_insts(ub) {
                    for v in f.dfg.inst_values(ui) {
                        let rv = f.dfg.resolve_aliases(v);
                        let db = match f.dfg.value_def(rv) {
                            ValueDef::Param(pb, _) => pb,
                            ValueDef::Result(di, _) => match f.layout.inst_block(di) {
                                Some(pb) => pb,
                                None => continue,
                            },
                            ValueDef::Union(..) => continue,
                        };
                        if db == ub || def_overflow[db] {
                            continue;
                        }
                        if !def_use_blocks[db].contains(&ub) {
                            if def_use_blocks[db].len() >= 32 {
                                def_overflow[db] = true;
                            } else {
                                def_use_blocks[db].push(ub);
                            }
                        }
                    }
                }
            }
            (reducible, def_use_blocks, def_overflow)
        }

        let (mut reducible_loop, mut def_use_blocks, mut def_overflow) =
            compute_guard_dom_info(&self.func, &self.domtree, &self.loop_analysis);
        let loops: Vec<crate::loop_analysis::Loop> = self.loop_analysis.loops().collect();
        let mut hoist_count = 0usize;

        for lp in loops {
            if hoist_count >= 8 || !reducible_loop[lp] {
                continue;
            }
            let h = self.loop_analysis.loop_header(lp);
            if !self.domtree.is_reachable(h) {
                continue;
            }
            let mut outside_preds = self
                .cfg
                .pred_iter(h)
                .filter(|p| !self.loop_analysis.is_in_loop(p.block, lp));
            let Some(pre_pred) = outside_preds.next() else {
                continue;
            };
            if outside_preds.next().is_some() || pre_pred.block == h {
                continue;
            }
            let pre_block = pre_pred.block;
            let pre_term = pre_pred.inst;
            let InstructionData::Jump {
                destination: pre_dest,
                ..
            } = self.func.dfg.insts[pre_term]
            else {
                continue;
            };
            if pre_dest.block(&self.func.dfg.value_lists) != h {
                continue;
            }
            let pre_args: Vec<BlockArg> = pre_dest.args(&self.func.dfg.value_lists).collect();

            let mut cur = h;
            let mut common_exit: Option<(Block, Vec<Value>)> = None;
            let mut chain: smallvec::SmallVec<[Block; 4]> = smallvec::SmallVec::new();

            for step in 0..4usize {
                if step > 0 {
                    if cur == h
                        || chain.contains(&cur)
                        || !self.loop_analysis.is_in_loop(cur, lp)
                        || self.cfg.pred_iter(cur).count() != 1
                    {
                        break;
                    }
                }
                chain.push(cur);
                let Some(term) = self.func.layout.last_inst(cur) else {
                    break;
                };
                if self
                    .func
                    .layout
                    .block_insts(cur)
                    .any(|i| i != term && !side_effect_free_guard_inst(&self.func, i))
                {
                    break;
                }
                let InstructionData::Brif {
                    arg: cond,
                    blocks: [bc0, bc1],
                    ..
                } = self.func.dfg.insts[term]
                else {
                    break;
                };
                let t0 = bc0.block(&self.func.dfg.value_lists);
                let t1 = bc1.block(&self.func.dfg.value_lists);
                let in0 = self.loop_analysis.is_in_loop(t0, lp);
                let in1 = self.loop_analysis.is_in_loop(t1, lp);
                let (exit_slot, exit_bc, exit_t, cont_bc, cont_t) = match (in0, in1) {
                    (false, true) => (0usize, bc0, t0, bc1, t1),
                    (true, false) => (1usize, bc1, t1, bc0, t0),
                    _ => break,
                };
                if cont_t == h
                    || chain.contains(&cont_t)
                    || cont_bc.len(&self.func.dfg.value_lists) != 0
                {
                    break;
                }
                let mut exit_vals: Vec<Value> = Vec::new();
                let mut args_ok = true;
                for a in exit_bc.args(&self.func.dfg.value_lists) {
                    let BlockArg::Value(v) = a else {
                        args_ok = false;
                        break;
                    };
                    let rv = self.func.dfg.resolve_aliases(v);
                    if !dom_pre(&self.func, &self.domtree, h, pre_block, rv) {
                        args_ok = false;
                        break;
                    }
                    exit_vals.push(rv);
                }
                if !args_ok {
                    break;
                }
                match &common_exit {
                    None => common_exit = Some((exit_t, exit_vals.clone())),
                    Some((et, ev)) if *et == exit_t && *ev == exit_vals => {}
                    _ => break,
                }

                let chain_dom_ok = self.domtree.block_dominates(cur, cont_t)
                    && chain.iter().all(|&gb| {
                        !def_overflow[gb]
                            && def_use_blocks[gb].iter().all(|&ub| {
                                chain.contains(&ub)
                                    || ub == cont_t
                                    || self.domtree.block_dominates(cont_t, ub)
                            })
                    });

                let mut clones: Vec<Inst> = Vec::new();
                if chain_dom_ok
                    && collect_clonable_cond(
                        &self.func,
                        &self.domtree,
                        h,
                        pre_block,
                        cond,
                        &mut clones,
                        3,
                    )
                {
                    let mut remap: FxHashMap<Value, Value> = FxHashMap::default();
                    for ci in clones {
                        let orig_res =
                            self.func.dfg.resolve_aliases(self.func.dfg.first_result(ci));
                        let new_inst = self.func.dfg.clone_inst(ci);
                        let mapped_vals: smallvec::SmallVec<[(Value, Value); 4]> = self
                            .func
                            .dfg
                            .inst_values(new_inst)
                            .map(|v| {
                                let rv = self.func.dfg.resolve_aliases(v);
                                (v, remap.get(&rv).copied().unwrap_or(rv))
                            })
                            .collect();
                        self.func.dfg.map_inst_values(new_inst, |v| {
                            mapped_vals
                                .iter()
                                .find(|&&(orig, _)| orig == v)
                                .map_or(v, |&(_, rep)| rep)
                        });
                        self.func.layout.insert_inst(new_inst, pre_term);
                        let new_res = self.func.dfg.first_result(new_inst);
                        remap.insert(orig_res, new_res);
                    }
                    let rc = self.func.dfg.resolve_aliases(cond);
                    let pre_cond = remap.get(&rc).copied().unwrap_or(rc);
                    let exit_bargs: Vec<BlockArg> =
                        exit_vals.into_iter().map(BlockArg::Value).collect();

                    {
                        let mut cur_pre = FuncCursor::new(&mut self.func).at_inst(pre_term);
                        if exit_slot == 0 {
                            cur_pre.ins().brif(pre_cond, exit_t, &exit_bargs, h, &pre_args);
                        } else {
                            cur_pre.ins().brif(pre_cond, h, &pre_args, exit_t, &exit_bargs);
                        }
                    }
                    self.func.layout.remove_inst(pre_term);

                    let dfg = &mut self.func.dfg;
                    let cont_call = BlockCall::new(cont_t, core::iter::empty(), &mut dfg.value_lists);
                    dfg.insts[term] = InstructionData::Jump {
                        opcode: Opcode::Jump,
                        destination: cont_call,
                    };
                    hoist_count += 1;
                    self.compute_cfg();
                    self.compute_domtree();
                    self.compute_loop_analysis();
                    (reducible_loop, def_use_blocks, def_overflow) = compute_guard_dom_info(
                        &self.func,
                        &self.domtree,
                        &self.loop_analysis,
                    );
                    break;
                }

                cur = cont_t;
            }
        }
    }

    /// PLIRON (`PLIRON_SLOT_BYTEFWD`, default on, `=0` off): byte-granular
    /// multi-store-to-load forwarding and dead-slot store elimination on small
    /// (`<= 32` B) non-escaping little-endian `ExplicitSlot`s before the
    /// compile-path egraph. Eliminates partial/unaligned store-to-load
    /// forwarding stalls from small enum/tuple packing (such as `Option<[u8; 4]>`
    /// at offset `+0`/`+1` in `miniz_oxide::inflate::core::decompress_fast`).
    fn stack_slot_byte_fwd(&mut self, isa: &dyn TargetIsa) -> bool {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::stackslot::StackSlotKind;
        use crate::ir::{
            Block, Endianness, Inst, InstBuilder, InstructionData, Opcode, StackSlot, Type, Value,
            ValueDef,
        };
        use crate::{FxHashMap, FxHashSet};
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_SLOT_BYTEFWD").as_deref() != Ok("0")) {
            return false;
        }
        if isa.endianness() != Endianness::Little || self.func.sized_stack_slots.is_empty() {
            return false;
        }
        if !self.cfg.is_valid() {
            self.compute_cfg();
        }
        if !self.domtree.is_valid() {
            self.compute_domtree();
        }

        let mut eligible: SecondaryMap<StackSlot, bool> = SecondaryMap::with_default(false);
        let mut any_cand = false;
        for (ss, data) in self.func.sized_stack_slots.iter() {
            if data.kind == StackSlotKind::ExplicitSlot
                && (1..=32).contains(&data.size)
                && data.key.is_none()
            {
                eligible[ss] = true;
                any_cand = true;
            }
        }
        if !any_cand {
            return false;
        }

        let iconst_i64 = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let rv = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(rv).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            }
        };

        let rpo: Vec<Block> = self.domtree.cfg_postorder().iter().copied().rev().collect();
        let mut addr_map: FxHashMap<Value, (StackSlot, i64)> = FxHashMap::default();
        let mut allowed_arith: FxHashSet<Inst> = FxHashSet::default();

        for &b in &rpo {
            for inst in self.func.layout.block_insts(b) {
                match self.func.dfg.insts[inst] {
                    InstructionData::StackAddr {
                        opcode: Opcode::StackAddr,
                        stack_slot,
                        offset,
                    } if eligible[stack_slot] => {
                        let res = self
                            .func
                            .dfg
                            .resolve_aliases(self.func.dfg.first_result(inst));
                        addr_map.insert(res, (stack_slot, i64::from(i32::from(offset))));
                    }
                    InstructionData::Binary {
                        opcode: op @ (Opcode::Iadd | Opcode::Isub),
                        args: [a, b_arg],
                    } => {
                        let ra = self.func.dfg.resolve_aliases(a);
                        let rb = self.func.dfg.resolve_aliases(b_arg);
                        // PLIRON: exact offsets only. A sum that leaves `i64`
                        // is not tracked, so the add is an ordinary use of the
                        // address and the slot drops out below. A saturated
                        // offset is a wrong one (`(p + K) - K` no longer comes
                        // back to `p`), and at `i64::MAX` it passed the bounds
                        // tests below by wrapping (fuzz seed 202817: a slice
                        // index panic in the forwarding walk).
                        if let Some(&(ss, base_off)) = addr_map.get(&ra)
                            && !addr_map.contains_key(&rb)
                            && let Some(k) = iconst_i64(&self.func, rb)
                            && let Some(new_off) = if op == Opcode::Iadd {
                                base_off.checked_add(k)
                            } else {
                                base_off.checked_sub(k)
                            }
                        {
                            let res = self
                                .func
                                .dfg
                                .resolve_aliases(self.func.dfg.first_result(inst));
                            addr_map.insert(res, (ss, new_off));
                            allowed_arith.insert(inst);
                        } else if op == Opcode::Iadd
                            && let Some(&(ss, base_off)) = addr_map.get(&rb)
                            && !addr_map.contains_key(&ra)
                            && let Some(k) = iconst_i64(&self.func, ra)
                            && let Some(new_off) = base_off.checked_add(k)
                        {
                            let res = self
                                .func
                                .dfg
                                .resolve_aliases(self.func.dfg.first_result(inst));
                            addr_map.insert(res, (ss, new_off));
                            allowed_arith.insert(inst);
                        }
                    }
                    _ => {}
                }
            }
        }
        if addr_map.is_empty() {
            return false;
        }

        let mut sret_calls: FxHashSet<(Inst, StackSlot)> = FxHashSet::default();
        let mut has_sret_call: SecondaryMap<StackSlot, bool> = SecondaryMap::with_default(false);

        for b in self.func.layout.blocks() {
            let reachable = self.domtree.is_reachable(b);
            for inst in self.func.layout.block_insts(b) {
                if !reachable {
                    if let InstructionData::StackAddr { stack_slot, .. } = self.func.dfg.insts[inst]
                    {
                        eligible[stack_slot] = false;
                    }
                }
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    let Some(&(ss, base_off)) = addr_map.get(&rv) else {
                        continue;
                    };
                    if !eligible[ss] {
                        continue;
                    }
                    if !reachable {
                        eligible[ss] = false;
                        continue;
                    }
                    if allowed_arith.contains(&inst) {
                        continue;
                    }
                    let slot_sz = i64::from(self.func.sized_stack_slots[ss].size);
                    let ok = match self.func.dfg.insts[inst] {
                        InstructionData::Load {
                            opcode,
                            arg,
                            flags,
                            offset,
                        } if self.func.dfg.resolve_aliases(arg) == rv => {
                            let mf = self.func.dfg.mem_flags[flags];
                            let res_ty = self
                                .func
                                .dfg
                                .value_type(self.func.dfg.first_result(inst));
                            let w: i64 = match opcode {
                                Opcode::Load => i64::from(res_ty.bytes()),
                                Opcode::Uload8 | Opcode::Sload8 => 1,
                                Opcode::Uload16 | Opcode::Sload16 => 2,
                                Opcode::Uload32 | Opcode::Sload32 => 4,
                                _ => -1,
                            };
                            let tot_off = base_off.saturating_add(i64::from(i32::from(offset)));
                            mf.notrap()
                                && !mf.volatile()
                                && mf.endianness(Endianness::Little) == Endianness::Little
                                && res_ty.is_int()
                                && !res_ty.is_vector()
                                && res_ty.bits() <= 64
                                && matches!(w, 1 | 2 | 4 | 8)
                                && tot_off >= 0
                                && tot_off <= slot_sz - w
                        }
                        InstructionData::Store {
                            opcode,
                            args: [data_v, addr_v],
                            flags,
                            offset,
                        } if self.func.dfg.resolve_aliases(addr_v) == rv
                            && self.func.dfg.resolve_aliases(data_v) != rv =>
                        {
                            let mf = self.func.dfg.mem_flags[flags];
                            let dty = self
                                .func
                                .dfg
                                .value_type(self.func.dfg.resolve_aliases(data_v));
                            let w: i64 = match opcode {
                                Opcode::Store => i64::from(dty.bytes()),
                                Opcode::Istore8 => 1,
                                Opcode::Istore16 => 2,
                                Opcode::Istore32 => 4,
                                _ => -1,
                            };
                            let tot_off = base_off.saturating_add(i64::from(i32::from(offset)));
                            mf.notrap()
                                && !mf.volatile()
                                && mf.endianness(Endianness::Little) == Endianness::Little
                                && dty.is_int()
                                && !dty.is_vector()
                                && dty.bits() <= 64
                                && matches!(w, 1 | 2 | 4 | 8)
                                && tot_off >= 0
                                && tot_off <= slot_sz - w
                        }
                        InstructionData::Call {
                            func_ref,
                            ref args,
                            ..
                        } if base_off == 0 => {
                            let sig = self.func.dfg.ext_funcs[func_ref].signature;
                            let cargs = args.as_slice(&self.func.dfg.value_lists);
                            let is_sret = cargs
                                .first()
                                .is_some_and(|&a0| self.func.dfg.resolve_aliases(a0) == rv)
                                && self.func.dfg.signatures[sig]
                                    .params
                                    .first()
                                    .is_some_and(|p| {
                                        p.purpose == crate::ir::ArgumentPurpose::StructReturn
                                    })
                                && !cargs[1..].iter().any(|&oa| {
                                    addr_map
                                        .get(&self.func.dfg.resolve_aliases(oa))
                                        .is_some_and(|&(oss, _)| oss == ss)
                                });
                            if is_sret {
                                sret_calls.insert((inst, ss));
                                has_sret_call[ss] = true;
                            }
                            is_sret
                        }
                        InstructionData::CallIndirect {
                            sig_ref,
                            ref args,
                            ..
                        } if base_off == 0 => {
                            let all_args = args.as_slice(&self.func.dfg.value_lists);
                            let callee_touches = all_args
                                .first()
                                .and_then(|&cv| addr_map.get(&self.func.dfg.resolve_aliases(cv)))
                                .is_some_and(|&(oss, _)| oss == ss);
                            let cargs = if all_args.is_empty() {
                                &[][..]
                            } else {
                                &all_args[1..]
                            };
                            let is_sret = !callee_touches
                                && cargs
                                    .first()
                                    .is_some_and(|&a0| self.func.dfg.resolve_aliases(a0) == rv)
                                && self.func.dfg.signatures[sig_ref]
                                    .params
                                    .first()
                                    .is_some_and(|p| {
                                        p.purpose == crate::ir::ArgumentPurpose::StructReturn
                                    })
                                && !cargs[1..].iter().any(|&oa| {
                                    addr_map
                                        .get(&self.func.dfg.resolve_aliases(oa))
                                        .is_some_and(|&(oss, _)| oss == ss)
                                });
                            if is_sret {
                                sret_calls.insert((inst, ss));
                                has_sret_call[ss] = true;
                            }
                            is_sret
                        }
                        _ => false,
                    };
                    if !ok {
                        eligible[ss] = false;
                    }
                }
            }
        }

        static SLOT_POST_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let slot_dse = *SLOT_POST_ON.get_or_init(|| {
            std::env::var("PLIRON_SLOT_BYTEFWD_POST").as_deref() != Ok("0")
        });
        let max_slots = if slot_dse { 128 } else { 32 };
        let mut slots: Vec<StackSlot> = Vec::new();
        let mut slot_idx: FxHashMap<StackSlot, usize> = FxHashMap::default();
        for (ss, _) in self.func.sized_stack_slots.iter() {
            if eligible[ss] && slots.len() < max_slots {
                slot_idx.insert(ss, slots.len());
                slots.push(ss);
            }
        }
        if slots.is_empty() {
            return false;
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SByte {
            Unknown,
            Const(u8),
            ValByte { base: Value, idx: u8 },
        }

        fn dom_at(
            f: &crate::ir::Function,
            dt: &crate::dominator_tree::DominatorTree,
            v: Value,
            b: Block,
        ) -> bool {
            let rv = f.dfg.resolve_aliases(v);
            let db = match f.dfg.value_def(rv) {
                ValueDef::Param(pb, _) => pb,
                ValueDef::Result(di, _) => match f.layout.inst_block(di) {
                    Some(pb) => pb,
                    None => return false,
                },
                ValueDef::Union(..) => return false,
            };
            db == b || dt.block_dominates(db, b)
        }

        fn decompose_val(
            f: &crate::ir::Function,
            synth_bytes: &FxHashMap<Value, [SByte; 8]>,
            v: Value,
            w: usize,
            depth: u8,
        ) -> [SByte; 8] {
            let rv = f.dfg.resolve_aliases(v);
            if let Some(&arr) = synth_bytes.get(&rv) {
                return arr;
            }
            let mut out = [SByte::Unknown; 8];
            if let Some(di) = f.dfg.value_def(rv).inst() {
                match f.dfg.insts[di] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => {
                        let bits = imm.bits() as u64;
                        for j in 0..w {
                            out[j] = SByte::Const(((bits >> (8 * j)) & 0xff) as u8);
                        }
                        return out;
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg,
                    } if depth > 0 => {
                        let rarg = f.dfg.resolve_aliases(arg);
                        let ib = (f.dfg.value_type(rarg).bytes() as usize).min(8);
                        let inner = decompose_val(f, synth_bytes, rarg, ib.min(w), depth - 1);
                        for j in 0..w {
                            out[j] = if j < ib { inner[j] } else { SByte::Const(0) };
                        }
                        return out;
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Ireduce,
                        arg,
                    } if depth > 0 => {
                        return decompose_val(f, synth_bytes, arg, w, depth - 1);
                    }
                    _ => {}
                }
            }
            for j in 0..w {
                out[j] = SByte::ValByte {
                    base: rv,
                    idx: j as u8,
                };
            }
            out
        }

        fn reconstruct_load(
            f: &mut crate::ir::Function,
            at_inst: Inst,
            opcode: Opcode,
            res_ty: Type,
            slice: &[SByte],
        ) -> Option<(Value, Option<[SByte; 8]>)> {
            let w = slice.len();
            let work_ty = Type::int((8 * w) as u16)?;
            let mut const_acc: u64 = 0;
            let mut runs: smallvec::SmallVec<[(usize, usize, Value, u8); 4]> =
                smallvec::SmallVec::new();
            let mut j = 0usize;
            while j < w {
                match slice[j] {
                    SByte::Unknown => return None,
                    SByte::Const(b) => {
                        const_acc |= u64::from(b) << (8 * j);
                        j += 1;
                    }
                    SByte::ValByte { base, idx } => {
                        let mut end = j + 1;
                        while end < w {
                            if let SByte::ValByte {
                                base: b2,
                                idx: idx2,
                            } = slice[end]
                                && b2 == base
                                && idx2 == idx + (end - j) as u8
                            {
                                end += 1;
                            } else {
                                break;
                            }
                        }
                        if runs.len() >= 4 {
                            return None;
                        }
                        runs.push((j, end - j, base, idx));
                        j = end;
                    }
                }
            }

            let mut cur = FuncCursor::new(f).at_inst(at_inst);
            let mut acc: Option<Value> = if const_acc != 0 || runs.is_empty() {
                Some(cur.ins().iconst(work_ty, const_acc as i64))
            } else {
                None
            };

            for &(start, len, base, idx0) in &runs {
                let base_ty = cur.func.dfg.value_type(base);
                let shifted = if idx0 > 0 {
                    let sh = cur.ins().iconst(base_ty, i64::from(8 * u32::from(idx0)));
                    cur.ins().ushr(base, sh)
                } else {
                    base
                };
                let resized = if base_ty.bits() > work_ty.bits() {
                    cur.ins().ireduce(work_ty, shifted)
                } else if base_ty.bits() < work_ty.bits() {
                    cur.ins().uextend(work_ty, shifted)
                } else {
                    shifted
                };
                let masked = if start + len < w {
                    let m = (1u64 << (8 * len)) - 1;
                    let mv = cur.ins().iconst(work_ty, m as i64);
                    cur.ins().band(resized, mv)
                } else {
                    resized
                };
                let piece = if start > 0 {
                    let sh = cur.ins().iconst(work_ty, (8 * start) as i64);
                    cur.ins().ishl(masked, sh)
                } else {
                    masked
                };
                acc = Some(match acc {
                    None => piece,
                    Some(prev) => cur.ins().bor(prev, piece),
                });
            }

            let raw = acc?;
            let final_val = match opcode {
                Opcode::Load => raw,
                Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32 => {
                    if res_ty.bits() > work_ty.bits() {
                        cur.ins().uextend(res_ty, raw)
                    } else {
                        raw
                    }
                }
                Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32 => {
                    if res_ty.bits() > work_ty.bits() {
                        cur.ins().sextend(res_ty, raw)
                    } else {
                        raw
                    }
                }
                _ => return None,
            };

            let memo = if matches!(
                opcode,
                Opcode::Load | Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32
            ) {
                let mut arr = [SByte::Const(0); 8];
                for (i, &sb) in slice.iter().enumerate() {
                    arr[i] = sb;
                }
                Some(arr)
            } else {
                None
            };
            Some((final_val, memo))
        }

        let mut visited: SecondaryMap<Block, bool> = SecondaryMap::with_default(false);
        let mut out_states: FxHashMap<Block, Vec<[SByte; 32]>> = FxHashMap::default();
        let mut synth_bytes: FxHashMap<Value, [SByte; 8]> = FxHashMap::default();
        let mut forwarded_any = false;
        let mut forwarded_slot = vec![false; slots.len()];

        for &b in &rpo {
            let mut preds: smallvec::SmallVec<[Block; 4]> = smallvec::SmallVec::new();
            for p in self.cfg.pred_iter(b) {
                if !preds.contains(&p.block) {
                    preds.push(p.block);
                }
            }
            let mut state: Vec<[SByte; 32]> =
                if preds.is_empty() || preds.iter().any(|&p| !visited[p]) {
                    vec![[SByte::Unknown; 32]; slots.len()]
                } else if preds.len() == 1 {
                    out_states[&preds[0]].clone()
                } else {
                    let mut acc = out_states[&preds[0]].clone();
                    for &p in &preds[1..] {
                        let ps = &out_states[&p];
                        for s in 0..slots.len() {
                            let sz = self.func.sized_stack_slots[slots[s]].size as usize;
                            for j in 0..sz {
                                if acc[s][j] != ps[s][j] {
                                    acc[s][j] = SByte::Unknown;
                                }
                            }
                        }
                    }
                    for s in 0..slots.len() {
                        let sz = self.func.sized_stack_slots[slots[s]].size as usize;
                        for j in 0..sz {
                            if let SByte::ValByte { base, .. } = acc[s][j]
                                && !dom_at(&self.func, &self.domtree, base, b)
                            {
                                acc[s][j] = SByte::Unknown;
                            }
                        }
                    }
                    acc
                };

            let mut recent_mem_loads: FxHashMap<(Value, i32, u8), Value> = FxHashMap::default();
            let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
            for inst in insts {
                match self.func.dfg.insts[inst] {
                    InstructionData::Store {
                        opcode,
                        args: [data_v, addr_v],
                        offset,
                        ..
                    } => {
                        let raddr = self.func.dfg.resolve_aliases(addr_v);
                        if let Some(&(ss, base_off)) = addr_map.get(&raddr)
                            && let Some(&sidx) = slot_idx.get(&ss)
                        {
                            let rdata = self.func.dfg.resolve_aliases(data_v);
                            let dty = self.func.dfg.value_type(rdata);
                            let w = match opcode {
                                Opcode::Store => dty.bytes() as usize,
                                Opcode::Istore8 => 1,
                                Opcode::Istore16 => 2,
                                Opcode::Istore32 => 4,
                                _ => unreachable!(),
                            };
                            let tot_off =
                                (base_off + i64::from(i32::from(offset))) as usize;
                            let bytes = decompose_val(&self.func, &synth_bytes, rdata, w, 3);
                            state[sidx][tot_off..tot_off + w].copy_from_slice(&bytes[..w]);
                            continue;
                        }
                        recent_mem_loads.clear();
                    }
                    InstructionData::Load {
                        opcode,
                        arg,
                        flags,
                        offset,
                    } => {
                        let raddr = self.func.dfg.resolve_aliases(arg);
                        if let Some(&(ss, base_off)) = addr_map.get(&raddr)
                            && let Some(&sidx) = slot_idx.get(&ss)
                        {
                            let res_ty = self
                                .func
                                .dfg
                                .value_type(self.func.dfg.first_result(inst));
                            let w = match opcode {
                                Opcode::Load => res_ty.bytes() as usize,
                                Opcode::Uload8 | Opcode::Sload8 => 1,
                                Opcode::Uload16 | Opcode::Sload16 => 2,
                                Opcode::Uload32 | Opcode::Sload32 => 4,
                                _ => unreachable!(),
                            };
                            let tot_off =
                                (base_off + i64::from(i32::from(offset))) as usize;
                            let slice: smallvec::SmallVec<[SByte; 8]> =
                                state[sidx][tot_off..tot_off + w].iter().copied().collect();
                            let all_ok = slice.iter().all(|sb| match *sb {
                                SByte::Unknown => false,
                                SByte::Const(_) => true,
                                SByte::ValByte { base, .. } => {
                                    dom_at(&self.func, &self.domtree, base, b)
                                }
                            });
                            if all_ok
                                && let Some((new_val, memo)) = reconstruct_load(
                                    &mut self.func,
                                    inst,
                                    opcode,
                                    res_ty,
                                    &slice,
                                )
                            {
                                let rnew = self.func.dfg.resolve_aliases(new_val);
                                if let Some(arr) = memo {
                                    synth_bytes.insert(rnew, arr);
                                }
                                let old_res = self.func.dfg.first_result(inst);
                                self.func.layout.remove_inst(inst);
                                self.func.dfg.detach_inst_results(inst);
                                self.func.dfg.change_to_alias(old_res, rnew);
                                forwarded_any = true;
                                forwarded_slot[sidx] = true;
                            }
                            continue;
                        }
                        let mf = self.func.dfg.mem_flags[flags];
                        let res = self
                            .func
                            .dfg
                            .resolve_aliases(self.func.dfg.first_result(inst));
                        let res_ty = self.func.dfg.value_type(res);
                        if !addr_map.contains_key(&raddr)
                            && mf.notrap()
                            && !mf.volatile()
                            && mf.endianness(Endianness::Little) == Endianness::Little
                            && res_ty.is_int()
                            && !res_ty.is_vector()
                        {
                            let off_b = i32::from(offset);
                            if opcode == Opcode::Load && matches!(res_ty.bytes(), 2 | 4 | 8) {
                                recent_mem_loads.insert((raddr, off_b, res_ty.bytes() as u8), res);
                            } else if matches!(opcode, Opcode::Load | Opcode::Uload8)
                                && (opcode == Opcode::Uload8 || res_ty.bytes() == 1)
                            {
                                'probe: for wb in [4u8, 8u8, 2u8] {
                                    for delta in 0..wb {
                                        if let Some(off_w) = off_b.checked_sub(i32::from(delta))
                                            && let Some(&v_word) =
                                                recent_mem_loads.get(&(raddr, off_w, wb))
                                        {
                                            let mut arr = [SByte::Const(0); 8];
                                            arr[0] = SByte::ValByte {
                                                base: v_word,
                                                idx: delta,
                                            };
                                            synth_bytes.insert(res, arr);
                                            break 'probe;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        let op = self.func.dfg.insts[inst].opcode();
                        if op.is_call() && !sret_calls.is_empty() {
                            for (sidx, &ss) in slots.iter().enumerate() {
                                if sret_calls.contains(&(inst, ss)) {
                                    state[sidx] = [SByte::Unknown; 32];
                                }
                            }
                        }
                        if op.can_store() || op.is_call() || op.other_side_effects() {
                            recent_mem_loads.clear();
                        }
                    }
                }
            }

            visited[b] = true;
            out_states.insert(b, state);
        }

        let mut changed_any = forwarded_any;
        if forwarded_any || slot_dse {
            let byte_mask = |off: usize, w: usize| -> u32 {
                if w >= 32 {
                    u32::MAX
                } else {
                    (((1u64 << w) - 1) << off) as u32
                }
            };
            let mut still_loaded: FxHashSet<StackSlot> = FxHashSet::default();
            let mut has_store: SecondaryMap<StackSlot, bool> = SecondaryMap::with_default(false);
            let mut slot_stores: Vec<(StackSlot, Inst)> = Vec::new();
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    match self.func.dfg.insts[inst] {
                        InstructionData::Load { arg, .. } => {
                            let raddr = self.func.dfg.resolve_aliases(arg);
                            if let Some(&(ss, _)) = addr_map.get(&raddr)
                                && slot_idx.contains_key(&ss)
                            {
                                still_loaded.insert(ss);
                            }
                        }
                        InstructionData::Store {
                            args: [_, addr_v], ..
                        } => {
                            let raddr = self.func.dfg.resolve_aliases(addr_v);
                            if let Some(&(ss, _)) = addr_map.get(&raddr)
                                && slot_idx.contains_key(&ss)
                            {
                                has_store[ss] = true;
                                slot_stores.push((ss, inst));
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (ss, st_inst) in slot_stores {
                if !has_sret_call[ss] && !still_loaded.contains(&ss) {
                    self.func.layout.remove_inst(st_inst);
                    changed_any = true;
                }
            }
            for (sidx, &ss) in slots.iter().enumerate() {
                if !has_sret_call[ss] && !still_loaded.contains(&ss) {
                    if self.func.sized_stack_slots[ss].size != 0 {
                        self.func.sized_stack_slots[ss].size = 0;
                    }
                    continue;
                }
                if !has_store[ss] || (!forwarded_slot[sidx] && !slot_dse) || rpo.len() > 2000 {
                    continue;
                }
                let slot_sz = self.func.sized_stack_slots[ss].size as usize;
                let full_mask = byte_mask(0, slot_sz);
                let mut sret_kill: FxHashMap<Inst, u32> = FxHashMap::default();
                if has_sret_call[ss] {
                    let entry_b = self.func.layout.entry_block();
                    let mut init_bkill: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                    for &b in &rpo {
                        let mut km = 0u32;
                        for inst in self.func.layout.block_insts(b) {
                            if sret_calls.contains(&(inst, ss)) {
                                km = u32::MAX;
                                break;
                            }
                            if let InstructionData::Store {
                                opcode,
                                args: [data_v, addr_v],
                                offset,
                                ..
                            } = self.func.dfg.insts[inst]
                            {
                                let raddr = self.func.dfg.resolve_aliases(addr_v);
                                if let Some(&(st_ss, base_off)) = addr_map.get(&raddr)
                                    && st_ss == ss
                                {
                                    let dty = self
                                        .func
                                        .dfg
                                        .value_type(self.func.dfg.resolve_aliases(data_v));
                                    let w = match opcode {
                                        Opcode::Store => dty.bytes() as usize,
                                        Opcode::Istore8 => 1,
                                        Opcode::Istore16 => 2,
                                        Opcode::Istore32 => 4,
                                        _ => unreachable!(),
                                    };
                                    let tot_off =
                                        (base_off + i64::from(i32::from(offset))) as usize;
                                    km |= byte_mask(tot_off, w);
                                }
                            }
                        }
                        init_bkill[b] = km;
                    }
                    let mut uninit_in: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                    let mut uninit_out: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                    for _ in 0..32 {
                        let mut changed = false;
                        for &b in &rpo {
                            let u_in = if Some(b) == entry_b {
                                full_mask
                            } else {
                                let mut m = 0u32;
                                for p in self.cfg.pred_iter(b) {
                                    m |= uninit_out[p.block];
                                }
                                m
                            };
                            let u_out = u_in & !init_bkill[b];
                            if u_in != uninit_in[b] || u_out != uninit_out[b] {
                                uninit_in[b] = u_in;
                                uninit_out[b] = u_out;
                                changed = true;
                            }
                        }
                        if !changed {
                            break;
                        }
                    }
                    for &b in &rpo {
                        let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
                        let mut cur_uninit = uninit_in[b];
                        for (idx, &inst) in insts.iter().enumerate() {
                            if let InstructionData::Store {
                                opcode,
                                args: [data_v, addr_v],
                                offset,
                                ..
                            } = self.func.dfg.insts[inst]
                            {
                                let raddr = self.func.dfg.resolve_aliases(addr_v);
                                if let Some(&(st_ss, base_off)) = addr_map.get(&raddr)
                                    && st_ss == ss
                                {
                                    let dty = self
                                        .func
                                        .dfg
                                        .value_type(self.func.dfg.resolve_aliases(data_v));
                                    let w = match opcode {
                                        Opcode::Store => dty.bytes() as usize,
                                        Opcode::Istore8 => 1,
                                        Opcode::Istore16 => 2,
                                        Opcode::Istore32 => 4,
                                        _ => unreachable!(),
                                    };
                                    let tot_off =
                                        (base_off + i64::from(i32::from(offset))) as usize;
                                    cur_uninit &= !byte_mask(tot_off, w);
                                }
                            } else if sret_calls.contains(&(inst, ss)) {
                                let mut post_read = 0u32;
                                let mut post_written = 0u32;
                                for &inst2 in &insts[idx + 1..] {
                                    match self.func.dfg.insts[inst2] {
                                        InstructionData::Load {
                                            opcode,
                                            arg,
                                            offset,
                                            ..
                                        } => {
                                            let raddr = self.func.dfg.resolve_aliases(arg);
                                            if let Some(&(ld_ss, base_off)) = addr_map.get(&raddr)
                                                && ld_ss == ss
                                            {
                                                let res_ty = self.func.dfg.value_type(
                                                    self.func.dfg.first_result(inst2),
                                                );
                                                let w = match opcode {
                                                    Opcode::Load => res_ty.bytes() as usize,
                                                    Opcode::Uload8 | Opcode::Sload8 => 1,
                                                    Opcode::Uload16 | Opcode::Sload16 => 2,
                                                    Opcode::Uload32 | Opcode::Sload32 => 4,
                                                    _ => unreachable!(),
                                                };
                                                let tot_off = (base_off
                                                    + i64::from(i32::from(offset)))
                                                    as usize;
                                                post_read |=
                                                    byte_mask(tot_off, w) & !post_written;
                                                continue;
                                            }
                                        }
                                        InstructionData::Store {
                                            opcode,
                                            args: [data_v, addr_v],
                                            offset,
                                            ..
                                        } => {
                                            let raddr = self.func.dfg.resolve_aliases(addr_v);
                                            if let Some(&(st_ss, base_off)) = addr_map.get(&raddr)
                                                && st_ss == ss
                                            {
                                                let dty = self.func.dfg.value_type(
                                                    self.func.dfg.resolve_aliases(data_v),
                                                );
                                                let w = match opcode {
                                                    Opcode::Store => dty.bytes() as usize,
                                                    Opcode::Istore8 => 1,
                                                    Opcode::Istore16 => 2,
                                                    Opcode::Istore32 => 4,
                                                    _ => unreachable!(),
                                                };
                                                let tot_off = (base_off
                                                    + i64::from(i32::from(offset)))
                                                    as usize;
                                                post_written |= byte_mask(tot_off, w);
                                                continue;
                                            }
                                        }
                                        _ => {}
                                    }
                                    let op2 = self.func.dfg.insts[inst2].opcode();
                                    if op2.is_call() || op2.other_side_effects() || op2.can_trap()
                                    {
                                        break;
                                    }
                                }
                                sret_kill.insert(inst, cur_uninit & post_read);
                                cur_uninit = 0;
                            }
                        }
                    }
                }

                let mut b_gen: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                let mut b_kill: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                for &b in &rpo {
                    let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
                    let mut g = 0u32;
                    let mut k = 0u32;
                    for &inst in insts.iter().rev() {
                        match self.func.dfg.insts[inst] {
                            InstructionData::Load {
                                opcode,
                                arg,
                                offset,
                                ..
                            } => {
                                let raddr = self.func.dfg.resolve_aliases(arg);
                                if let Some(&(ld_ss, base_off)) = addr_map.get(&raddr)
                                    && ld_ss == ss
                                {
                                    let res_ty = self
                                        .func
                                        .dfg
                                        .value_type(self.func.dfg.first_result(inst));
                                    let w = match opcode {
                                        Opcode::Load => res_ty.bytes() as usize,
                                        Opcode::Uload8 | Opcode::Sload8 => 1,
                                        Opcode::Uload16 | Opcode::Sload16 => 2,
                                        Opcode::Uload32 | Opcode::Sload32 => 4,
                                        _ => unreachable!(),
                                    };
                                    let tot_off =
                                        (base_off + i64::from(i32::from(offset))) as usize;
                                    g |= byte_mask(tot_off, w);
                                }
                            }
                            InstructionData::Store {
                                opcode,
                                args: [data_v, addr_v],
                                offset,
                                ..
                            } => {
                                let raddr = self.func.dfg.resolve_aliases(addr_v);
                                if let Some(&(st_ss, base_off)) = addr_map.get(&raddr)
                                    && st_ss == ss
                                {
                                    let dty = self
                                        .func
                                        .dfg
                                        .value_type(self.func.dfg.resolve_aliases(data_v));
                                    let w = match opcode {
                                        Opcode::Store => dty.bytes() as usize,
                                        Opcode::Istore8 => 1,
                                        Opcode::Istore16 => 2,
                                        Opcode::Istore32 => 4,
                                        _ => unreachable!(),
                                    };
                                    let tot_off =
                                        (base_off + i64::from(i32::from(offset))) as usize;
                                    let m = byte_mask(tot_off, w);
                                    g &= !m;
                                    k |= m;
                                }
                            }
                            _ if sret_calls.contains(&(inst, ss)) => {
                                let km = sret_kill.get(&inst).copied().unwrap_or(0);
                                g &= !km;
                                k |= km;
                            }
                            _ => {}
                        }
                    }
                    b_gen[b] = g;
                    b_kill[b] = k;
                }

                let mut live_in: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                let mut live_out: SecondaryMap<Block, u32> = SecondaryMap::with_default(0);
                let mut converged = false;
                for _ in 0..32 {
                    let mut changed = false;
                    for &b in rpo.iter().rev() {
                        let mut l_out = 0u32;
                        for succ in self.cfg.succ_iter(b) {
                            l_out |= live_in[succ];
                        }
                        let l_in = b_gen[b] | (l_out & !b_kill[b]);
                        if l_out != live_out[b] || l_in != live_in[b] {
                            live_out[b] = l_out;
                            live_in[b] = l_in;
                            changed = true;
                        }
                    }
                    if !changed {
                        converged = true;
                        break;
                    }
                }

                if converged {
                    for &b in &rpo {
                        let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
                        let mut live = live_out[b];
                        for &inst in insts.iter().rev() {
                            match self.func.dfg.insts[inst] {
                                InstructionData::Load {
                                    opcode,
                                    arg,
                                    offset,
                                    ..
                                } => {
                                    let raddr = self.func.dfg.resolve_aliases(arg);
                                    if let Some(&(ld_ss, base_off)) = addr_map.get(&raddr)
                                        && ld_ss == ss
                                    {
                                        let res_ty = self
                                            .func
                                            .dfg
                                            .value_type(self.func.dfg.first_result(inst));
                                        let w = match opcode {
                                            Opcode::Load => res_ty.bytes() as usize,
                                            Opcode::Uload8 | Opcode::Sload8 => 1,
                                            Opcode::Uload16 | Opcode::Sload16 => 2,
                                            Opcode::Uload32 | Opcode::Sload32 => 4,
                                            _ => unreachable!(),
                                        };
                                        let tot_off =
                                            (base_off + i64::from(i32::from(offset))) as usize;
                                        live |= byte_mask(tot_off, w);
                                    }
                                }
                                InstructionData::Store {
                                    opcode,
                                    args: [data_v, addr_v],
                                    offset,
                                    ..
                                } => {
                                    let raddr = self.func.dfg.resolve_aliases(addr_v);
                                    if let Some(&(st_ss, base_off)) = addr_map.get(&raddr)
                                        && st_ss == ss
                                    {
                                        let dty = self
                                            .func
                                            .dfg
                                            .value_type(self.func.dfg.resolve_aliases(data_v));
                                        let w = match opcode {
                                            Opcode::Store => dty.bytes() as usize,
                                            Opcode::Istore8 => 1,
                                            Opcode::Istore16 => 2,
                                            Opcode::Istore32 => 4,
                                            _ => unreachable!(),
                                        };
                                        let tot_off =
                                            (base_off + i64::from(i32::from(offset))) as usize;
                                        let m = byte_mask(tot_off, w);
                                        if (live & m) == 0 {
                                            self.func.layout.remove_inst(inst);
                                            changed_any = true;
                                        }
                                        live &= !m;
                                    }
                                }
                                _ if sret_calls.contains(&(inst, ss)) => {
                                    let km = sret_kill.get(&inst).copied().unwrap_or(0);
                                    live &= !km;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            if changed_any {
                self.func.dfg.resolve_all_aliases();
            }
        }
        changed_any
    }

    /// Fold constant-condition `brif (iconst K)` terminators produced when
    /// `stack_slot_byte_fwd` + `egraph_pass` resolve an enum discriminant test.
    /// Returns whether any branch was folded.
    fn fold_const_brif(&mut self, isa: &dyn TargetIsa) -> CodegenResult<bool> {
        use crate::ir::{InstructionData, Opcode};

        let mut any_folded = false;
        let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
        for b in blocks {
            let Some(term) = self.func.layout.last_inst(b) else {
                continue;
            };
            let InstructionData::Brif {
                arg,
                blocks: [bc0, bc1],
                ..
            } = self.func.dfg.insts[term]
            else {
                continue;
            };
            let rarg = self.func.dfg.resolve_aliases(arg);
            let Some(di) = self.func.dfg.value_def(rarg).inst() else {
                continue;
            };
            let InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } = self.func.dfg.insts[di]
            else {
                continue;
            };
            let ty = self.func.dfg.value_type(rarg);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                continue;
            }
            let mask = if ty.bits() == 64 {
                u64::MAX
            } else {
                (1u64 << ty.bits()) - 1
            };
            let dest = if (imm.bits() as u64 & mask) != 0 {
                bc0
            } else {
                bc1
            };
            self.func.dfg.insts[term] = InstructionData::Jump {
                opcode: Opcode::Jump,
                destination: dest,
            };
            any_folded = true;
        }
        if any_folded {
            self.compute_cfg();
            self.compute_domtree();
            self.eliminate_unreachable_code(isa)?;
            self.compute_domtree();
            self.remove_constant_phis(isa)?;
            self.func.dfg.resolve_all_aliases();
        }
        Ok(any_folded)
    }

    /// PLIRON (`PLIRON_JOIN_PROJ`, default on, `=0` off): when a multi-pred
    /// join block `J` receives an integer block parameter `p` whose only uses
    /// in the entire function are `1..=2` bitwise/difference projections inside
    /// `J` (`band(p, mask)` and/or `band(isub(ireduce(L), ireduce(p)), mask)`),
    /// and EVERY predecessor edge `pred_e -> J` already has those exact
    /// projected values precomputed in `dom(pred_e)`, pass the precomputed
    /// projected values instead of raw `p` whenever doing so kills `arg_e`
    /// before `pred_e`'s terminator (eliminating the three per-probe
    /// `mov %r13, %rax` copies before `and $0x7fff` in `miniz_oxide`
    /// `compress_inner`'s 3-probe hash chain).
    fn cold_join_param_proj(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{
            Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
        };
        use crate::{FxHashMap, FxHashSet};
        use cranelift_entity::SecondaryMap;

        static MAX_PROJS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let max_projs = *MAX_PROJS.get_or_init(|| {
            match std::env::var("PLIRON_JOIN_PROJ").as_deref() {
                Ok("0") => 0,
                Ok("2") => 2,
                _ => 1,
            }
        });
        static SUBMASK_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let submask_on = *SUBMASK_ON.get_or_init(|| {
            std::env::var("PLIRON_JOIN_PROJ_SUBMASK").as_deref() != Ok("0")
        });
        if max_projs == 0 {
            return;
        }
        let scan_cap = if submask_on { max_projs.max(2) } else { max_projs };
        if self.func.layout.num_blocks() < 3 {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();

        let iconst_masked = |f: &crate::ir::Function, v: Value, ty: Type| -> Option<u64> {
            let rv = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(rv).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    let mask = if ty.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << ty.bits()) - 1
                    };
                    Some((imm.bits() as u64) & mask)
                }
                _ => None,
            }
        };

        let mut incoming: SecondaryMap<
            Block,
            smallvec::SmallVec<[(Block, Inst, usize); 4]>,
        > = SecondaryMap::with_capacity(self.func.dfg.num_blocks());
        let mut incoming_bad: SecondaryMap<Block, bool> = SecondaryMap::with_default(false);
        let mut val_use_count: SecondaryMap<Value, u8> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        let mut val_uses: SecondaryMap<Value, smallvec::SmallVec<[(Block, Inst); 8]>> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());

        let mut band_const_map: FxHashMap<
            (Value, u64, Type),
            smallvec::SmallVec<[(Block, Value); 2]>,
        > = FxHashMap::default();
        let mut sub_band_map: FxHashMap<
            (Value, Value, u64, Type),
            smallvec::SmallVec<[(Block, Value); 2]>,
        > = FxHashMap::default();
        let mut ireduce_src: FxHashMap<Value, Value> = FxHashMap::default();

        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for inst in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    val_use_count[rv] = val_use_count[rv].saturating_add(1).min(9);
                    if val_use_count[rv] <= 8 {
                        val_uses[rv].push((b, inst));
                    }
                }
                match self.func.dfg.insts[inst] {
                    InstructionData::Unary {
                        opcode: Opcode::Ireduce,
                        arg,
                    } => {
                        let res = self
                            .func
                            .dfg
                            .resolve_aliases(self.func.dfg.first_result(inst));
                        ireduce_src.insert(res, self.func.dfg.resolve_aliases(arg));
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Band,
                        args: [a, b_arg],
                    } => {
                        let res = self
                            .func
                            .dfg
                            .resolve_aliases(self.func.dfg.first_result(inst));
                        let ty = self.func.dfg.value_type(res);
                        if ty.is_int() && !ty.is_vector() && ty.bits() <= 64 {
                            let ra = self.func.dfg.resolve_aliases(a);
                            let rb = self.func.dfg.resolve_aliases(b_arg);
                            let xm = if let Some(m) = iconst_masked(&self.func, rb, ty) {
                                Some((ra, m))
                            } else if let Some(m) = iconst_masked(&self.func, ra, ty) {
                                Some((rb, m))
                            } else {
                                None
                            };
                            if let Some((x, m)) = xm {
                                let ent = band_const_map.entry((x, m, ty)).or_default();
                                if ent.len() < 4 {
                                    ent.push((b, res));
                                }
                                if let Some(si) = self.func.dfg.value_def(x).inst()
                                    && let InstructionData::Binary {
                                        opcode: Opcode::Isub,
                                        args: [sa, sb],
                                    } = self.func.dfg.insts[si]
                                {
                                    let rsa = self.func.dfg.resolve_aliases(sa);
                                    let rsb = self.func.dfg.resolve_aliases(sb);
                                    let sent =
                                        sub_band_map.entry((rsa, rsb, m, ty)).or_default();
                                    if sent.len() < 4 {
                                        sent.push((b, res));
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(term) = self.func.layout.last_inst(b) {
                let is_try_or_jt = matches!(
                    self.func.dfg.insts[term],
                    InstructionData::BranchTable { .. }
                        | InstructionData::TryCall { .. }
                        | InstructionData::TryCallIndirect { .. }
                );
                for (slot, bc) in self.func.dfg.insts[term]
                    .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    let tb = bc.block(&self.func.dfg.value_lists);
                    if is_try_or_jt
                        || tb == b
                        || bc
                            .args(&self.func.dfg.value_lists)
                            .any(|a| !matches!(a, BlockArg::Value(_)))
                    {
                        incoming_bad[tb] = true;
                        continue;
                    }
                    if incoming[tb].len() >= 16 {
                        incoming_bad[tb] = true;
                    } else {
                        incoming[tb].push((b, term, slot));
                    }
                }
            }
        }

        enum Proj {
            BandMask {
                insts: smallvec::SmallVec<[(Inst, Value); 4]>,
                mask: u64,
            },
            SubReduceMask {
                red_sub_insts: smallvec::SmallVec<[(Option<Inst>, Inst); 2]>,
                band_insts: smallvec::SmallVec<[(Inst, Value); 4]>,
                out_ty: Type,
                lhs_wide: Value,
                mask: u64,
            },
        }

        let entry_block = self.func.layout.entry_block();
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        let mut touched_terms: FxHashSet<Inst> = FxHashSet::default();
        let mut any_changed = false;

        for j_block in blocks {
            if Some(j_block) == entry_block
                || !self.domtree.is_reachable(j_block)
                || incoming_bad[j_block]
                || incoming[j_block].len() < 2
            {
                continue;
            }
            let edges = incoming[j_block].clone();
            if edges.iter().any(|&(pb, ti, _)| {
                touched_terms.contains(&ti)
                    || pb == j_block
                    || self.domtree.block_dominates(j_block, pb)
            }) {
                continue;
            }
            let params: Vec<Value> = self.func.dfg.block_params(j_block).to_vec();
            if params.is_empty() {
                continue;
            }
            if self.func.layout.last_inst(j_block).is_none() {
                continue;
            }

            for (p_idx, &p) in params.iter().enumerate() {
                let pty = self.func.dfg.value_type(p);
                if !pty.is_int() || pty.is_vector() || pty.bits() > 64 {
                    continue;
                }
                let ucnt = val_use_count[p];
                if !(1..=8).contains(&ucnt) {
                    continue;
                }
                let mut projs: smallvec::SmallVec<[Proj; 2]> = smallvec::SmallVec::new();
                let mut proj_ok = true;
                for &(ub, u_inst) in &val_uses[p] {
                    if ub != j_block && !self.domtree.block_dominates(j_block, ub) {
                        proj_ok = false;
                        break;
                    }
                    match self.func.dfg.insts[u_inst] {
                        InstructionData::Binary {
                            opcode: Opcode::Band,
                            args: [ba, bb],
                        } => {
                            let rba = self.func.dfg.resolve_aliases(ba);
                            let rbb = self.func.dfg.resolve_aliases(bb);
                            let m_opt = if rba == p && rbb != p {
                                iconst_masked(&self.func, rbb, pty)
                            } else if rbb == p && rba != p {
                                iconst_masked(&self.func, rba, pty)
                            } else {
                                None
                            };
                            let Some(mask) = m_opt else {
                                proj_ok = false;
                                break;
                            };
                            let res = self.func.dfg.first_result(u_inst);
                            if let Some(Proj::BandMask { insts, .. }) = projs
                                .iter_mut()
                                .find(|pr| matches!(pr, Proj::BandMask { mask: m2, .. } if *m2 == mask))
                            {
                                insts.push((u_inst, res));
                            } else if projs.len() < scan_cap {
                                let mut insts = smallvec::SmallVec::new();
                                insts.push((u_inst, res));
                                projs.push(Proj::BandMask { insts, mask });
                            } else {
                                proj_ok = false;
                                break;
                            }
                        }
                        InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: [sa, sb],
                        } if self.func.dfg.resolve_aliases(sb) == p
                            && self.func.dfg.resolve_aliases(sa) != p =>
                        {
                            let lhs_wide = self.func.dfg.resolve_aliases(sa);
                            let sub_res = self
                                .func
                                .dfg
                                .resolve_aliases(self.func.dfg.first_result(u_inst));
                            if self.func.dfg.value_type(lhs_wide) != pty
                                || !(1..=8).contains(&val_use_count[sub_res])
                            {
                                proj_ok = false;
                                break;
                            }
                            let mut sub_mask: Option<u64> = None;
                            let mut cur_bands: smallvec::SmallVec<[(Inst, Value); 4]> =
                                smallvec::SmallVec::new();
                            for &(band_b, band_inst) in &val_uses[sub_res] {
                                if band_b != j_block
                                    && !self.domtree.block_dominates(j_block, band_b)
                                {
                                    proj_ok = false;
                                    break;
                                }
                                let InstructionData::Binary {
                                    opcode: Opcode::Band,
                                    args: [ba, bb],
                                } = self.func.dfg.insts[band_inst]
                                else {
                                    proj_ok = false;
                                    break;
                                };
                                let rba = self.func.dfg.resolve_aliases(ba);
                                let rbb = self.func.dfg.resolve_aliases(bb);
                                let m_opt = if rba == sub_res && rbb != sub_res {
                                    iconst_masked(&self.func, rbb, pty)
                                } else if rbb == sub_res && rba != sub_res {
                                    iconst_masked(&self.func, rba, pty)
                                } else {
                                    None
                                };
                                let Some(m) = m_opt else {
                                    proj_ok = false;
                                    break;
                                };
                                match sub_mask {
                                    None => sub_mask = Some(m),
                                    Some(prev_m) if prev_m == m => {}
                                    _ => {
                                        proj_ok = false;
                                        break;
                                    }
                                }
                                cur_bands.push((band_inst, self.func.dfg.first_result(band_inst)));
                            }
                            if !proj_ok {
                                break;
                            }
                            let Some(mask) = sub_mask else {
                                proj_ok = false;
                                break;
                            };
                            if let Some(Proj::SubReduceMask {
                                red_sub_insts,
                                band_insts,
                                ..
                            }) = projs.iter_mut().find(|pr| {
                                matches!(
                                    pr,
                                    Proj::SubReduceMask {
                                        out_ty: oty2,
                                        lhs_wide: lw2,
                                        mask: m2,
                                        ..
                                    } if *oty2 == pty && *lw2 == lhs_wide && *m2 == mask
                                )
                            }) {
                                red_sub_insts.push((None, u_inst));
                                band_insts.extend(cur_bands);
                            } else if projs.len() < scan_cap {
                                let mut red_sub_insts = smallvec::SmallVec::new();
                                red_sub_insts.push((None, u_inst));
                                projs.push(Proj::SubReduceMask {
                                    red_sub_insts,
                                    band_insts: cur_bands,
                                    out_ty: pty,
                                    lhs_wide,
                                    mask,
                                });
                            } else {
                                proj_ok = false;
                                break;
                            }
                        }
                        InstructionData::Unary {
                            opcode: Opcode::Ireduce,
                            arg,
                        } if self.func.dfg.resolve_aliases(arg) == p => {
                            let red_res = self
                                .func
                                .dfg
                                .resolve_aliases(self.func.dfg.first_result(u_inst));
                            let out_ty = self.func.dfg.value_type(red_res);
                            if out_ty.bits() >= pty.bits() || val_use_count[red_res] != 1 {
                                proj_ok = false;
                                break;
                            }
                            let (sub_b, sub_inst) = val_uses[red_res][0];
                            if sub_b != j_block && !self.domtree.block_dominates(j_block, sub_b) {
                                proj_ok = false;
                                break;
                            }
                            let InstructionData::Binary {
                                opcode: Opcode::Isub,
                                args: [sa, sb],
                            } = self.func.dfg.insts[sub_inst]
                            else {
                                proj_ok = false;
                                break;
                            };
                            let rsa = self.func.dfg.resolve_aliases(sa);
                            let rsb = self.func.dfg.resolve_aliases(sb);
                            if rsb != red_res || rsa == red_res {
                                proj_ok = false;
                                break;
                            }
                            let Some(&lhs_wide) = ireduce_src.get(&rsa) else {
                                proj_ok = false;
                                break;
                            };
                            if self.func.dfg.value_type(lhs_wide) != pty {
                                proj_ok = false;
                                break;
                            }
                            let sub_res = self
                                .func
                                .dfg
                                .resolve_aliases(self.func.dfg.first_result(sub_inst));
                            if !(1..=8).contains(&val_use_count[sub_res]) {
                                proj_ok = false;
                                break;
                            }
                            let mut sub_mask: Option<u64> = None;
                            let mut cur_bands: smallvec::SmallVec<[(Inst, Value); 4]> =
                                smallvec::SmallVec::new();
                            for &(band_b, band_inst) in &val_uses[sub_res] {
                                if band_b != j_block
                                    && !self.domtree.block_dominates(j_block, band_b)
                                {
                                    proj_ok = false;
                                    break;
                                }
                                let InstructionData::Binary {
                                    opcode: Opcode::Band,
                                    args: [ba, bb],
                                } = self.func.dfg.insts[band_inst]
                                else {
                                    proj_ok = false;
                                    break;
                                };
                                let rba = self.func.dfg.resolve_aliases(ba);
                                let rbb = self.func.dfg.resolve_aliases(bb);
                                let m_opt = if rba == sub_res && rbb != sub_res {
                                    iconst_masked(&self.func, rbb, out_ty)
                                } else if rbb == sub_res && rba != sub_res {
                                    iconst_masked(&self.func, rba, out_ty)
                                } else {
                                    None
                                };
                                let Some(m) = m_opt else {
                                    proj_ok = false;
                                    break;
                                };
                                match sub_mask {
                                    None => sub_mask = Some(m),
                                    Some(prev_m) if prev_m == m => {}
                                    _ => {
                                        proj_ok = false;
                                        break;
                                    }
                                }
                                cur_bands.push((band_inst, self.func.dfg.first_result(band_inst)));
                            }
                            if !proj_ok {
                                break;
                            }
                            let Some(mask) = sub_mask else {
                                proj_ok = false;
                                break;
                            };
                            if let Some(Proj::SubReduceMask {
                                red_sub_insts,
                                band_insts,
                                ..
                            }) = projs.iter_mut().find(|pr| {
                                matches!(
                                    pr,
                                    Proj::SubReduceMask {
                                        out_ty: oty2,
                                        lhs_wide: lw2,
                                        mask: m2,
                                        ..
                                    } if *oty2 == out_ty && *lw2 == lhs_wide && *m2 == mask
                                )
                            }) {
                                red_sub_insts.push((Some(u_inst), sub_inst));
                                band_insts.extend(cur_bands);
                            } else if projs.len() < scan_cap {
                                let mut red_sub_insts = smallvec::SmallVec::new();
                                red_sub_insts.push((Some(u_inst), sub_inst));
                                projs.push(Proj::SubReduceMask {
                                    red_sub_insts,
                                    band_insts: cur_bands,
                                    out_ty,
                                    lhs_wide,
                                    mask,
                                });
                            } else {
                                proj_ok = false;
                                break;
                            }
                        }
                        _ => {
                            proj_ok = false;
                            break;
                        }
                    }
                }
                if !proj_ok || projs.is_empty() {
                    continue;
                }

                // Submask recovery (`1 -> 1` parameter forwarding): when `p`
                // has two projections `dist = (lhs_wide - p) & m_sub` and
                // `idx = p & m_band` with `m_sub = 2^k - 1` (`k >= 1`) and
                // `(m_band & !m_sub) == 0`, `((lhs_wide - dist) & m_band)` is
                // bit-identical to `(p & m_band)` modulo `2^k`. Forwarding only
                // `dist` keeps block parameter count at 1 while killing `probe`
                // in every incoming hash-chain probe block.
                let mut submask_recovery: Option<(usize, usize, Value, u64)> = None;
                if projs.len() > max_projs {
                    if projs.len() == 2 && submask_on {
                        let pair = match (&projs[0], &projs[1]) {
                            (
                                Proj::SubReduceMask {
                                    lhs_wide,
                                    mask: m_sub,
                                    ..
                                },
                                Proj::BandMask { mask: m_band, .. },
                            ) => Some((0usize, 1usize, *lhs_wide, *m_sub, *m_band)),
                            (
                                Proj::BandMask { mask: m_band, .. },
                                Proj::SubReduceMask {
                                    lhs_wide,
                                    mask: m_sub,
                                    ..
                                },
                            ) => Some((1usize, 0usize, *lhs_wide, *m_sub, *m_band)),
                            _ => None,
                        };
                        if let Some((s_idx, b_idx, lhs_wide, m_sub, m_band)) = pair
                            && m_sub > 0
                            && (m_sub & m_sub.wrapping_add(1)) == 0
                            && (m_band & !m_sub) == 0
                        {
                            let lhs_b = match self.func.dfg.value_def(lhs_wide) {
                                crate::ir::ValueDef::Param(b, _) => Some(b),
                                crate::ir::ValueDef::Result(di, _) => {
                                    self.func.layout.inst_block(di)
                                }
                                crate::ir::ValueDef::Union(..) => None,
                            };
                            if lhs_b.is_some_and(|lb| {
                                lb != j_block && self.domtree.block_dominates(lb, j_block)
                            }) {
                                submask_recovery = Some((s_idx, b_idx, lhs_wide, m_band));
                            }
                        }
                    }
                    if submask_recovery.is_none() {
                        continue;
                    }
                }

                let mut edge_vals: Vec<smallvec::SmallVec<[Value; 2]>> =
                    Vec::with_capacity(edges.len());
                let mut all_edges_ok = true;
                let mut any_kills_arg = false;

                for &(pred_b, term_e, slot_e) in &edges {
                    let bc = self.func.dfg.insts[term_e]
                        .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                        [slot_e];
                    let Some(BlockArg::Value(raw_arg)) =
                        bc.args(&self.func.dfg.value_lists).nth(p_idx)
                    else {
                        all_edges_ok = false;
                        break;
                    };
                    let arg_e = self.func.dfg.resolve_aliases(raw_arg);
                    let mut matched: smallvec::SmallVec<[Value; 2]> = smallvec::SmallVec::new();
                    for (proj_i, proj) in projs.iter().enumerate() {
                        if let Some((s_idx, _, _, _)) = submask_recovery
                            && proj_i != s_idx
                        {
                            continue;
                        }
                        let found = match *proj {
                            Proj::BandMask { mask, .. } => band_const_map
                                .get(&(arg_e, mask, pty))
                                .and_then(|list| {
                                    list.iter()
                                        .find(|&&(db, _)| {
                                            db == pred_b
                                                || self.domtree.block_dominates(db, pred_b)
                                        })
                                        .map(|&(_, v)| v)
                                }),
                            Proj::SubReduceMask { lhs_wide, mask, .. } => sub_band_map
                                .get(&(lhs_wide, arg_e, mask, pty))
                                .and_then(|list| {
                                    list.iter()
                                        .find(|&&(db, _)| {
                                            db == pred_b
                                                || self.domtree.block_dominates(db, pred_b)
                                        })
                                        .map(|&(_, v)| v)
                                }),
                        };
                        let Some(fv) = found else {
                            all_edges_ok = false;
                            break;
                        };
                        matched.push(fv);
                    }
                    if !all_edges_ok {
                        break;
                    }
                    if val_use_count[arg_e] <= 8 {
                        let term_occurrences = val_uses[arg_e]
                            .iter()
                            .filter(|&&(ub, ui)| ub == pred_b && ui == term_e)
                            .count();
                        let other_ok = val_uses[arg_e].iter().all(|&(ub, _ui)| {
                            if ub == pred_b {
                                true
                            } else {
                                self.domtree.block_dominates(ub, pred_b)
                            }
                        });
                        if term_occurrences == 1 && other_ok {
                            any_kills_arg = true;
                        }
                    }
                    edge_vals.push(matched);
                }

                if !all_edges_ok || !any_kills_arg {
                    continue;
                }

                let n_forwarded = if submask_recovery.is_some() {
                    1
                } else {
                    projs.len()
                };
                let mut new_params: smallvec::SmallVec<[Value; 2]> = smallvec::SmallVec::new();
                for _ in 0..n_forwarded {
                    new_params.push(self.func.dfg.append_block_param(j_block, pty));
                }
                self.func.dfg.remove_block_param(p);

                for (edge_i, &(_, term_e, slot_e)) in edges.iter().enumerate() {
                    touched_terms.insert(term_e);
                    let dfg = &mut self.func.dfg;
                    let old_args: Vec<BlockArg> = dfg.insts[term_e]
                        .branch_destination(&dfg.jump_tables, &dfg.exception_tables)[slot_e]
                        .args(&dfg.value_lists)
                        .collect();
                    let mut new_args: Vec<BlockArg> = old_args
                        .into_iter()
                        .enumerate()
                        .filter(|&(idx, _)| idx != p_idx)
                        .map(|(_, a)| a)
                        .collect();
                    for &mv in &edge_vals[edge_i] {
                        new_args.push(BlockArg::Value(mv));
                    }
                    let nb = BlockCall::new(j_block, new_args.into_iter(), &mut dfg.value_lists);
                    dfg.insts[term_e]
                        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                        [slot_e] = nb;
                }

                if let Some((s_idx, b_idx, lhs_wide, m_band)) = submask_recovery {
                    let p_dist = new_params[0];
                    if let Proj::SubReduceMask {
                        red_sub_insts,
                        band_insts,
                        out_ty,
                        ..
                    } = &projs[s_idx]
                    {
                        let v_out = if *out_ty == pty {
                            p_dist
                        } else {
                            let first = self.func.layout.first_inst(j_block).unwrap();
                            FuncCursor::new(&mut self.func)
                                .at_inst(first)
                                .ins()
                                .ireduce(*out_ty, p_dist)
                        };
                        for &(band_inst, out_res) in band_insts {
                            self.func.layout.remove_inst(band_inst);
                            self.func.dfg.detach_inst_results(band_inst);
                            self.func.dfg.change_to_alias(out_res, v_out);
                        }
                        for &(red_inst, sub_inst) in red_sub_insts {
                            self.func.layout.remove_inst(sub_inst);
                            self.func.dfg.detach_inst_results(sub_inst);
                            if let Some(ri) = red_inst {
                                self.func.layout.remove_inst(ri);
                                self.func.dfg.detach_inst_results(ri);
                            }
                        }
                    }
                    if let Proj::BandMask { insts, .. } = &projs[b_idx] {
                        let first = self.func.layout.first_inst(j_block).unwrap();
                        let mut cur = FuncCursor::new(&mut self.func).at_inst(first);
                        let v_rec = cur.ins().isub(lhs_wide, p_dist);
                        let v_mask = cur.ins().iconst(pty, m_band as i64);
                        let v_idx = cur.ins().band(v_rec, v_mask);
                        for &(inst, res) in insts {
                            self.func.layout.remove_inst(inst);
                            self.func.dfg.detach_inst_results(inst);
                            self.func.dfg.change_to_alias(res, v_idx);
                        }
                    }
                } else {
                    for (proj, &p_new) in projs.iter().zip(new_params.iter()) {
                        match proj {
                            Proj::BandMask { insts, .. } => {
                                for &(inst, res) in insts {
                                    self.func.layout.remove_inst(inst);
                                    self.func.dfg.detach_inst_results(inst);
                                    self.func.dfg.change_to_alias(res, p_new);
                                }
                            }
                            Proj::SubReduceMask {
                                red_sub_insts,
                                band_insts,
                                out_ty,
                                ..
                            } => {
                                let v_red = if *out_ty == pty {
                                    p_new
                                } else {
                                    let first = self.func.layout.first_inst(j_block).unwrap();
                                    FuncCursor::new(&mut self.func)
                                        .at_inst(first)
                                        .ins()
                                        .ireduce(*out_ty, p_new)
                                };
                                for &(band_inst, out_res) in band_insts {
                                    self.func.layout.remove_inst(band_inst);
                                    self.func.dfg.detach_inst_results(band_inst);
                                    self.func.dfg.change_to_alias(out_res, v_red);
                                }
                                for &(red_inst, sub_inst) in red_sub_insts {
                                    self.func.layout.remove_inst(sub_inst);
                                    self.func.dfg.detach_inst_results(sub_inst);
                                    if let Some(ri) = red_inst {
                                        self.func.layout.remove_inst(ri);
                                        self.func.dfg.detach_inst_results(ri);
                                    }
                                }
                            }
                        }
                    }
                }
                any_changed = true;
                break;
            }
        }

        if any_changed {
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_NARROW_BAND_CSE`, default on, `=0` off): post-egraph
    /// cross-width `band` deduplication when `extends.isle` pushes `ireduce.i32`
    /// down through `band.i64(x, mask)` and `iadd.i64` (`0 < mask <= u32::MAX`),
    /// splitting a single shared 32-bit-masked index into parallel `i64` and
    /// `i32` `add`+`and` trees (such as all 10+ dictionary-insertion ring-buffer
    /// `pos & 0x7fff` sites in `miniz_oxide::deflate::core::compress_inner`).
    fn narrow_band_cse(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{Block, Inst, InstBuilder, InstructionData, Opcode, Type, Value, types};
        use crate::FxHashMap;
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_NARROW_BAND_CSE").as_deref() != Ok("0")) {
            return;
        }
        let Some(entry_block) = self.func.layout.entry_block() else {
            return;
        };
        if !self.cfg.is_valid() {
            self.compute_cfg();
        }
        if !self.domtree.is_valid() {
            self.compute_domtree();
        }

        let iconst_bits = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let rv = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(rv).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            }
        };

        let split_const = |f: &crate::ir::Function, v: Value| -> (Value, u32) {
            let rv = f.dfg.resolve_aliases(v);
            if let Some(di) = f.dfg.value_def(rv).inst() {
                match f.dfg.insts[di] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [a, b],
                    } => {
                        let ra = f.dfg.resolve_aliases(a);
                        let rb = f.dfg.resolve_aliases(b);
                        if let Some(k) = iconst_bits(f, rb) {
                            return (ra, k as u32);
                        }
                        if let Some(k) = iconst_bits(f, ra) {
                            return (rb, k as u32);
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [a, b],
                    } => {
                        let ra = f.dfg.resolve_aliases(a);
                        let rb = f.dfg.resolve_aliases(b);
                        if let Some(k) = iconst_bits(f, rb) {
                            return (ra, 0u32.wrapping_sub(k as u32));
                        }
                    }
                    _ => {}
                }
            }
            (rv, 0)
        };

        let key_i64 = |f: &crate::ir::Function, v64: Value, extra_k: u32| -> (Value, Option<Value>, u32) {
            let (t1, k1) = split_const(f, v64);
            let (t2, k2) = split_const(f, t1);
            let k_base = extra_k.wrapping_add(k1).wrapping_add(k2);
            if let Some(di) = f.dfg.value_def(t2).inst()
                && let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [x, y],
                } = f.dfg.insts[di]
            {
                let (x2, kx) = split_const(f, x);
                let (y2, ky) = split_const(f, y);
                if iconst_bits(f, x2).is_none() && iconst_bits(f, y2).is_none() {
                    let k_tot = k_base.wrapping_add(kx).wrapping_add(ky);
                    return if x2 <= y2 {
                        (x2, Some(y2), k_tot)
                    } else {
                        (y2, Some(x2), k_tot)
                    };
                }
            }
            (t2, None, k_base)
        };

        let mut ireduce_src: FxHashMap<Value, Value> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for inst in self.func.layout.block_insts(b) {
                if let InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg,
                } = self.func.dfg.insts[inst]
                {
                    let res = self
                        .func
                        .dfg
                        .resolve_aliases(self.func.dfg.first_result(inst));
                    let rarg = self.func.dfg.resolve_aliases(arg);
                    if self.func.dfg.value_type(res) == types::I32
                        && self.func.dfg.value_type(rarg) == types::I64
                    {
                        ireduce_src.insert(res, rarg);
                    }
                }
            }
        }
        if ireduce_src.is_empty() {
            return;
        }

        enum Frame {
            Enter(Block),
            Leave(usize),
        }

        let mut seen_bands: FxHashMap<(Value, Option<Value>, u32, u32), (Type, Value)> =
            FxHashMap::default();
        let mut undo: Vec<(Value, Option<Value>, u32, u32)> = Vec::new();
        let mut stack: Vec<Frame> = vec![Frame::Enter(entry_block)];
        let mut any_csed = false;

        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Leave(saved_len) => {
                    while undo.len() > saved_len {
                        if let Some(k) = undo.pop() {
                            seen_bands.remove(&k);
                        }
                    }
                }
                Frame::Enter(b) => {
                    let saved_len = undo.len();
                    stack.push(Frame::Leave(saved_len));
                    let children: smallvec::SmallVec<[Block; 8]> =
                        self.domtree.children(b).collect();
                    for &child in children.iter().rev() {
                        stack.push(Frame::Enter(child));
                    }

                    let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
                    for inst in insts {
                        let InstructionData::Binary {
                            opcode: Opcode::Band,
                            args: [a, b_arg],
                        } = self.func.dfg.insts[inst]
                        else {
                            continue;
                        };
                        let res = self.func.dfg.first_result(inst);
                        let rres = self.func.dfg.resolve_aliases(res);
                        let ty = self.func.dfg.value_type(rres);
                        if ty != types::I32 && ty != types::I64 {
                            continue;
                        }
                        let ra = self.func.dfg.resolve_aliases(a);
                        let rb = self.func.dfg.resolve_aliases(b_arg);
                        let xm = if let Some(k) = iconst_bits(&self.func, rb) {
                            Some((ra, k))
                        } else if let Some(k) = iconst_bits(&self.func, ra) {
                            Some((rb, k))
                        } else {
                            None
                        };
                        let Some((x_val, raw_mask)) = xm else {
                            continue;
                        };
                        let mask_u64 = if ty == types::I32 {
                            (raw_mask as u64) & 0xffff_ffff
                        } else {
                            raw_mask as u64
                        };
                        if mask_u64 == 0 || mask_u64 > 0xffff_ffff {
                            continue;
                        }
                        let mask32 = mask_u64 as u32;

                        let (a64, b64, k32) = if ty == types::I64 {
                            key_i64(&self.func, x_val, 0)
                        } else {
                            let (t1, k1) = split_const(&self.func, x_val);
                            let (t2, k2) = split_const(&self.func, t1);
                            let k_base = k1.wrapping_add(k2);
                            if let Some(&w64) = ireduce_src.get(&t2) {
                                key_i64(&self.func, w64, k_base)
                            } else if let Some(di) = self.func.dfg.value_def(t2).inst()
                                && let InstructionData::Binary {
                                    opcode: Opcode::Iadd,
                                    args: [x32, y32],
                                } = self.func.dfg.insts[di]
                            {
                                let (x32b, kx) = split_const(&self.func, x32);
                                let (y32b, ky) = split_const(&self.func, y32);
                                if let (Some(&wx64), Some(&wy64)) =
                                    (ireduce_src.get(&x32b), ireduce_src.get(&y32b))
                                {
                                    let (wx64b, kwx) = split_const(&self.func, wx64);
                                    let (wy64b, kwy) = split_const(&self.func, wy64);
                                    if iconst_bits(&self.func, wx64b).is_none()
                                        && iconst_bits(&self.func, wy64b).is_none()
                                    {
                                        let k_tot = k_base
                                            .wrapping_add(kx)
                                            .wrapping_add(ky)
                                            .wrapping_add(kwx)
                                            .wrapping_add(kwy);
                                        if wx64b <= wy64b {
                                            (wx64b, Some(wy64b), k_tot)
                                        } else {
                                            (wy64b, Some(wx64b), k_tot)
                                        }
                                    } else {
                                        (t2, None, k_base)
                                    }
                                } else {
                                    (t2, None, k_base)
                                }
                            } else {
                                (t2, None, k_base)
                            }
                        };

                        if iconst_bits(&self.func, a64).is_some() {
                            continue;
                        }
                        let key = (a64, b64, k32, mask32);
                        if let Some(&(dom_ty, dom_val)) = seen_bands.get(&key) {
                            let rep = if dom_ty == ty {
                                dom_val
                            } else if dom_ty == types::I64 && ty == types::I32 {
                                FuncCursor::new(&mut self.func)
                                    .at_inst(inst)
                                    .ins()
                                    .ireduce(types::I32, dom_val)
                            } else {
                                FuncCursor::new(&mut self.func)
                                    .at_inst(inst)
                                    .ins()
                                    .uextend(types::I64, dom_val)
                            };
                            self.func.layout.remove_inst(inst);
                            self.func.dfg.detach_inst_results(inst);
                            self.func.dfg.change_to_alias(res, rep);
                            any_csed = true;
                        } else {
                            seen_bands.insert(key, (ty, rres));
                            undo.push(key);
                        }
                    }
                }
            }
        }

        if any_csed {
            self.func.dfg.resolve_all_aliases();
            let mut uses: SecondaryMap<Value, u32> =
                SecondaryMap::with_capacity(self.func.dfg.num_values());
            let rpo: Vec<Block> = self.domtree.cfg_postorder().iter().copied().rev().collect();
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(inst) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        uses[rv] = uses[rv].saturating_add(1);
                    }
                }
            }
            for &b in rpo.iter().rev() {
                let insts: Vec<Inst> = self.func.layout.block_insts(b).collect();
                for &inst in insts.iter().rev() {
                    let op = self.func.dfg.insts[inst].opcode();
                    if !matches!(
                        op,
                        Opcode::Iadd
                            | Opcode::Isub
                            | Opcode::Band
                            | Opcode::Bor
                            | Opcode::Bxor
                            | Opcode::Ireduce
                            | Opcode::Uextend
                            | Opcode::Iconst
                    ) {
                        continue;
                    }
                    let results = self.func.dfg.inst_results(inst);
                    if results.len() == 1 && uses[results[0]] == 0 {
                        let args: smallvec::SmallVec<[Value; 2]> =
                            self.func.dfg.inst_values(inst).collect();
                        self.func.layout.remove_inst(inst);
                        for a in args {
                            let ra = self.func.dfg.resolve_aliases(a);
                            uses[ra] = uses[ra].saturating_sub(1);
                        }
                    }
                }
            }
        }
    }

    /// PLIRON (`PLIRON_MERGE_JMP_BLOCKS`, default on, `=0` off): contract
    /// straight-line `A -> Jump(B)` edges when `B` (`!= A`, `!= entry`) has
    /// `A`'s unconditional `Jump` as its sole CFG incoming edge across the
    /// entire function. Merging `B` into `A` exposes cross-trampoline load
    /// sinking (`cmp mem, reg`), addressing-mode folding, egraph GVN, and
    /// `lastuse_schedule` (such as `block47 -> block123 -> block122 -> block50`
    /// in `regex_syntax::try_is_word_character` and empty probe trampolines in
    /// `miniz_oxide::deflate::core::compress_inner`).
    fn merge_single_pred_jumps(&mut self) {
        use crate::ir::{Block, BlockArg, InstructionData, Value};
        use cranelift_entity::SecondaryMap;

        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| {
            match std::env::var("PLIRON_MERGE_JMP_BLOCKS").as_deref() {
                Ok("0") => 0,
                Ok("2") => 2,
                _ => 1,
            }
        });
        if mode == 0 {
            return;
        }
        let Some(entry_block) = self.func.layout.entry_block() else {
            return;
        };

        if !self.cfg.is_valid() {
            self.compute_cfg();
        }
        if !self.domtree.is_valid() {
            self.compute_domtree();
        }
        if mode == 2 && !self.loop_analysis.is_valid() {
            self.compute_loop_analysis();
        }

        let mut pred_edges: SecondaryMap<Block, u32> =
            SecondaryMap::with_capacity(self.func.dfg.num_blocks());
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for inst in self.func.layout.block_insts(b) {
                for bc in self.func.dfg.insts[inst]
                    .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                {
                    let tb = bc.block(&self.func.dfg.value_lists);
                    pred_edges[tb] = pred_edges[tb].saturating_add(1);
                }
            }
        }

        let mut removed: SecondaryMap<Block, bool> = SecondaryMap::with_default(false);
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        let mut any_merged = false;

        for b in blocks {
            if removed[b] || !self.domtree.is_reachable(b) {
                continue;
            }
            loop {
                let Some(term) = self.func.layout.last_inst(b) else {
                    break;
                };
                let InstructionData::Jump { destination, .. } = self.func.dfg.insts[term] else {
                    break;
                };
                let succ = destination.block(&self.func.dfg.value_lists);
                if succ == b
                    || succ == entry_block
                    || removed[succ]
                    || pred_edges[succ] != 1
                    || self.func.layout.is_cold(b) != self.func.layout.is_cold(succ)
                    || (mode == 2
                        && (self.loop_analysis.innermost_loop(b).is_some()
                            || self.loop_analysis.innermost_loop(succ).is_some()))
                {
                    break;
                }
                let b_is_tramp = self.func.layout.first_inst(b) == Some(term);
                let succ_is_tramp =
                    self.func.layout.first_inst(succ) == self.func.layout.last_inst(succ);
                if !b_is_tramp && !succ_is_tramp {
                    let mut total_insts = 0usize;
                    let mut has_call = false;
                    for inst in self.func.layout.block_insts(b) {
                        if inst == term {
                            continue;
                        }
                        if self.func.dfg.insts[inst].opcode().is_call() {
                            has_call = true;
                            break;
                        }
                        total_insts += 1;
                        if total_insts > 32 {
                            break;
                        }
                    }
                    if !has_call && total_insts <= 32 {
                        for inst in self.func.layout.block_insts(succ) {
                            if self.func.dfg.insts[inst].opcode().is_call() {
                                has_call = true;
                                break;
                            }
                            total_insts += 1;
                            if total_insts > 32 {
                                break;
                            }
                        }
                    }
                    if has_call || total_insts > 32 {
                        break;
                    }
                }
                let mut j_args: smallvec::SmallVec<[Value; 4]> = smallvec::SmallVec::new();
                let mut args_ok = true;
                for a in destination.args(&self.func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        j_args.push(self.func.dfg.resolve_aliases(v));
                    } else {
                        args_ok = false;
                        break;
                    }
                }
                let b_params: smallvec::SmallVec<[Value; 4]> =
                    self.func.dfg.block_params(succ).iter().copied().collect();
                if !args_ok
                    || j_args.len() != b_params.len()
                    || b_params
                        .iter()
                        .zip(j_args.iter())
                        .any(|(&bp, &ja)| self.func.dfg.value_type(bp) != self.func.dfg.value_type(ja))
                {
                    break;
                }

                self.func.layout.remove_inst(term);
                for (bp, ja) in b_params.into_iter().zip(j_args.into_iter()).rev() {
                    self.func.dfg.remove_block_param(bp);
                    if bp != ja {
                        self.func.dfg.change_to_alias(bp, ja);
                    }
                }
                while let Some(inst) = self.func.layout.first_inst(succ) {
                    self.func.layout.remove_inst(inst);
                    self.func.layout.append_inst(inst, b);
                }
                match self.func.layout.unlikely_arm(succ) {
                    Some(arm) => self.func.layout.set_unlikely_arm(b, arm),
                    None => self.func.layout.clear_unlikely_arm(b),
                }
                self.func.layout.clear_unlikely_arm(succ);
                if self.func.layout.prof_count(b).is_none()
                    && let Some(c) = self.func.layout.prof_count(succ)
                {
                    self.func.layout.set_prof_count(b, c);
                }
                self.func.layout.remove_block(succ);
                removed[succ] = true;
                any_merged = true;
            }
        }

        if any_merged {
            self.func.dfg.resolve_all_aliases();
            self.loop_analysis.clear();
            self.compute_cfg();
            self.compute_domtree();
        }
    }

    /// PLIRON (`PLIRON_JOIN_SHIFT_UNPACK`, default on, `=0` off): when a
    /// multi-predecessor join block `J` receives an integer block parameter `p`
    /// (`I32` or `I64`, width `W`) whose only uses in the function are
    /// `ushr(p, iconst(K))` (`0 < K < W`), and every incoming edge passes
    /// `ishl(x_e, iconst(K))` with the identical shift `K` (such as scalarized
    /// `Option<char>` / `Option<u32>` payloads in `LookMatcher::is_word_unicode_negate`),
    /// pass `x_e` (masked to `W - K` bits only when not already proven
    /// zero-extended) directly to `J` and eliminate both the `ishl`s and `ushr`s.
    fn join_shift_unpack(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Type, Value};
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_JOIN_SHIFT_UNPACK").as_deref() != Ok("0")) {
            return;
        }
        let Some(entry_block) = self.func.layout.entry_block() else {
            return;
        };
        if !self.domtree.is_valid() {
            self.compute_domtree();
        }

        let iconst_masked = |f: &crate::ir::Function, v: Value, ty: Type| -> Option<u64> {
            let rv = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(rv).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    let mask = if ty.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << ty.bits()) - 1
                    };
                    Some((imm.bits() as u64) & mask)
                }
                _ => None,
            }
        };

        fn known_zero_above(
            f: &crate::ir::Function,
            v: Value,
            keep_bits: u32,
            depth: u32,
        ) -> bool {
            if keep_bits == 0 {
                return false;
            }
            let rv = f.dfg.resolve_aliases(v);
            let ty = f.dfg.value_type(rv);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                return false;
            }
            if u32::from(ty.bits()) <= keep_bits {
                return true;
            }
            let keep_mask = (1u64 << keep_bits) - 1;
            let Some(di) = f.dfg.value_def(rv).inst() else {
                return false;
            };
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    let ty_mask = if ty.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << ty.bits()) - 1
                    };
                    ((imm.bits() as u64) & ty_mask & !keep_mask) == 0
                }
                InstructionData::Unary {
                    opcode: Opcode::Uextend,
                    arg,
                } => u32::from(f.dfg.value_type(arg).bits()) <= keep_bits,
                InstructionData::Load {
                    opcode: Opcode::Uload8,
                    ..
                } => 8 <= keep_bits,
                InstructionData::Load {
                    opcode: Opcode::Uload16,
                    ..
                } => 16 <= keep_bits,
                InstructionData::Load {
                    opcode: Opcode::Uload32,
                    ..
                } => 32 <= keep_bits,
                InstructionData::Binary {
                    opcode: Opcode::Ushr,
                    args: [_, sh_v],
                } => {
                    if let Some(sh_di) = f.dfg.value_def(f.dfg.resolve_aliases(sh_v)).inst()
                        && let InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm,
                        } = f.dfg.insts[sh_di]
                    {
                        let sh = (imm.bits() as u64) & (u64::from(ty.bits()) - 1);
                        u32::from(ty.bits()).saturating_sub(sh as u32) <= keep_bits
                    } else {
                        false
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Band,
                    args: [a, b],
                } => {
                    let const_ok = |x: Value| -> bool {
                        if let Some(x_di) = f.dfg.value_def(f.dfg.resolve_aliases(x)).inst()
                            && let InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } = f.dfg.insts[x_di]
                        {
                            let ty_mask = if ty.bits() == 64 {
                                u64::MAX
                            } else {
                                (1u64 << ty.bits()) - 1
                            };
                            return ((imm.bits() as u64) & ty_mask & !keep_mask) == 0;
                        }
                        false
                    };
                    const_ok(a)
                        || const_ok(b)
                        || (depth < 4
                            && (known_zero_above(f, a, keep_bits, depth + 1)
                                || known_zero_above(f, b, keep_bits, depth + 1)))
                }
                InstructionData::Binary {
                    opcode: Opcode::Bor | Opcode::Bxor,
                    args: [a, b],
                } => {
                    depth < 4
                        && known_zero_above(f, a, keep_bits, depth + 1)
                        && known_zero_above(f, b, keep_bits, depth + 1)
                }
                InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    args: [a, sh_v],
                } => {
                    if depth >= 4 {
                        return false;
                    }
                    if let Some(sh_di) = f.dfg.value_def(f.dfg.resolve_aliases(sh_v)).inst()
                        && let InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm,
                        } = f.dfg.insts[sh_di]
                    {
                        let sh = ((imm.bits() as u64) & (u64::from(ty.bits()) - 1)) as u32;
                        sh < keep_bits && known_zero_above(f, a, keep_bits - sh, depth + 1)
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }

        let mut uses_of: SecondaryMap<Value, smallvec::SmallVec<[Inst; 4]>> =
            SecondaryMap::with_capacity(self.func.dfg.num_values());
        let mut in_edges: SecondaryMap<Block, smallvec::SmallVec<[(Block, Inst, usize); 4]>> =
            SecondaryMap::with_capacity(self.func.dfg.num_blocks());
        let mut bad_target: SecondaryMap<Block, bool> = SecondaryMap::with_default(false);

        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            for inst in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(inst) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    if !uses_of[rv].contains(&inst) {
                        uses_of[rv].push(inst);
                    }
                }
                let is_jmp_or_brif = matches!(
                    self.func.dfg.insts[inst],
                    InstructionData::Jump { .. } | InstructionData::Brif { .. }
                );
                for (slot, bc) in self.func.dfg.insts[inst]
                    .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    let tb = bc.block(&self.func.dfg.value_lists);
                    if !is_jmp_or_brif || tb == b {
                        bad_target[tb] = true;
                    } else {
                        in_edges[tb].push((b, inst, slot));
                    }
                }
            }
        }

        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        let mut any_changed = false;

        for j_block in blocks {
            if j_block == entry_block
                || !self.domtree.is_reachable(j_block)
                || bad_target[j_block]
                || in_edges[j_block].len() < 2
            {
                continue;
            }
            let params: smallvec::SmallVec<[Value; 4]> =
                self.func.dfg.block_params(j_block).iter().copied().collect();
            if params.is_empty() {
                continue;
            }

            for (p_idx, &p) in params.iter().enumerate() {
                let pty = self.func.dfg.value_type(p);
                if pty != crate::ir::types::I32 && pty != crate::ir::types::I64 {
                    continue;
                }
                let w_bits = u64::from(pty.bits());
                if uses_of[p].is_empty() {
                    continue;
                }
                let mut shift_k: Option<u64> = None;
                let mut all_ushr = true;
                for &u_inst in &uses_of[p] {
                    let InstructionData::Binary {
                        opcode: Opcode::Ushr,
                        args: [lhs, rhs],
                    } = self.func.dfg.insts[u_inst]
                    else {
                        all_ushr = false;
                        break;
                    };
                    if self.func.dfg.resolve_aliases(lhs) != p
                        || self.func.dfg.resolve_aliases(rhs) == p
                    {
                        all_ushr = false;
                        break;
                    }
                    let Some(raw_k) = iconst_masked(&self.func, rhs, pty) else {
                        all_ushr = false;
                        break;
                    };
                    let k = raw_k & (w_bits - 1);
                    if k == 0 || k >= w_bits {
                        all_ushr = false;
                        break;
                    }
                    if let Some(prev_k) = shift_k {
                        if prev_k != k {
                            all_ushr = false;
                            break;
                        }
                    } else {
                        shift_k = Some(k);
                    }
                }
                let Some(k) = shift_k.filter(|_| all_ushr) else {
                    continue;
                };

                let mut edge_sources: smallvec::SmallVec<[Value; 4]> = smallvec::SmallVec::new();
                let mut edges_ok = true;
                for &(_, term_e, slot_e) in &in_edges[j_block] {
                    let bc = self.func.dfg.insts[term_e]
                        .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)[slot_e];
                    let Some(BlockArg::Value(arg_v)) = bc.args(&self.func.dfg.value_lists).nth(p_idx)
                    else {
                        edges_ok = false;
                        break;
                    };
                    let rarg = self.func.dfg.resolve_aliases(arg_v);
                    let Some(shl_inst) = self.func.dfg.value_def(rarg).inst() else {
                        edges_ok = false;
                        break;
                    };
                    let InstructionData::Binary {
                        opcode: Opcode::Ishl,
                        args: [x_raw, sh_arg],
                    } = self.func.dfg.insts[shl_inst]
                    else {
                        edges_ok = false;
                        break;
                    };
                    let Some(sh_raw) = iconst_masked(&self.func, sh_arg, pty) else {
                        edges_ok = false;
                        break;
                    };
                    if (sh_raw & (w_bits - 1)) != k {
                        edges_ok = false;
                        break;
                    }
                    edge_sources.push(self.func.dfg.resolve_aliases(x_raw));
                }
                if !edges_ok {
                    continue;
                }

                let keep_bits = u32::from(pty.bits()) - (k as u32);
                let keep_mask = (1u64 << keep_bits) - 1;
                let edges_copy = in_edges[j_block].clone();
                for (&(_, term_e, slot_e), x_e) in edges_copy.iter().zip(edge_sources.into_iter()) {
                    let new_v = if known_zero_above(&self.func, x_e, keep_bits, 0) {
                        x_e
                    } else {
                        let mut cur = FuncCursor::new(&mut self.func).at_inst(term_e);
                        let mv = cur.ins().iconst(pty, keep_mask as i64);
                        cur.ins().band(x_e, mv)
                    };
                    let dfg = &mut self.func.dfg;
                    let mut args: Vec<BlockArg> = dfg.insts[term_e]
                        .branch_destination(&dfg.jump_tables, &dfg.exception_tables)[slot_e]
                        .args(&dfg.value_lists)
                        .collect();
                    args[p_idx] = BlockArg::Value(new_v);
                    let new_bc = BlockCall::new(j_block, args.into_iter(), &mut dfg.value_lists);
                    let dests = dfg.insts[term_e]
                        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                    dests[slot_e] = new_bc;
                }

                let ushr_insts = uses_of[p].clone();
                for u_inst in ushr_insts {
                    let res = self.func.dfg.first_result(u_inst);
                    self.func.layout.remove_inst(u_inst);
                    self.func.dfg.detach_inst_results(u_inst);
                    self.func.dfg.change_to_alias(res, p);
                }
                any_changed = true;
            }
        }

        if any_changed {
            self.func.dfg.resolve_all_aliases();
            let mut use_count: SecondaryMap<Value, u32> =
                SecondaryMap::with_capacity(self.func.dfg.num_values());
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(inst) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        use_count[rv] = use_count[rv].saturating_add(1);
                    }
                }
            }
            let all_blocks: Vec<Block> = self.func.layout.blocks().collect();
            for b in all_blocks {
                let mut cur_opt = self.func.layout.last_inst(b);
                while let Some(inst) = cur_opt {
                    let prev = self.func.layout.prev_inst(inst);
                    if matches!(
                        self.func.dfg.insts[inst].opcode(),
                        Opcode::Ishl | Opcode::Iconst
                    ) {
                        let r = self.func.dfg.first_result(inst);
                        if use_count[r] == 0 {
                            let args: smallvec::SmallVec<[Value; 2]> =
                                self.func.dfg.inst_values(inst).collect();
                            for v in args {
                                let rv = self.func.dfg.resolve_aliases(v);
                                use_count[rv] = use_count[rv].saturating_sub(1);
                            }
                            self.func.layout.remove_inst(inst);
                        }
                    }
                    cur_opt = prev;
                }
            }
        }
    }

    /// PLIRON (`PLIRON_CONST_JOIN_THREAD`, default on, `=0` off): jump-thread
    /// incoming edges that pass constant arguments into tiny pure 1-block (`j1`)
    /// or 2-block (`j1 -> j2`) join diamonds when substituting the constant
    /// (plus strict-inequality `end != idx` facts from `pred`'s dominator chain)
    /// resolves the join's branch(es) to a single target `BlockCall`, and fold
    /// `j2`'s branch when all remaining incoming edges to `j1` resolve `j2` to
    /// the opposite arm (`LookMatcher::is_word_unicode_negate` UTF-8 fast paths).
    fn const_join_thread(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::condcodes::{CondCode, IntCC};
        use crate::ir::{Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Type, Value};
        use crate::FxHashMap;
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_CONST_JOIN_THREAD").as_deref() != Ok("0")) {
            return;
        }
        let Some(entry_block) = self.func.layout.entry_block() else {
            return;
        };

        #[derive(Clone, Copy)]
        enum Sym {
            Const(u64),
            Sub(Value, Value),
            Val(Value),
        }

        let ty_mask = |ty: Type| -> u64 {
            if ty.bits() == 64 {
                u64::MAX
            } else {
                (1u64 << ty.bits()) - 1
            }
        };

        let eval_intcc = |cc: IntCC, ty: Type, a: u64, b: u64| -> bool {
            let m = ty_mask(ty);
            let ua = a & m;
            let ub = b & m;
            let shift = 64 - u32::from(ty.bits());
            let sa = ((ua << shift) as i64) >> shift;
            let sb = ((ub << shift) as i64) >> shift;
            match cc {
                IntCC::Equal => ua == ub,
                IntCC::NotEqual => ua != ub,
                IntCC::UnsignedLessThan => ua < ub,
                IntCC::UnsignedLessThanOrEqual => ua <= ub,
                IntCC::UnsignedGreaterThan => ua > ub,
                IntCC::UnsignedGreaterThanOrEqual => ua >= ub,
                IntCC::SignedLessThan => sa < sb,
                IntCC::SignedLessThanOrEqual => sa <= sb,
                IntCC::SignedGreaterThan => sa > sb,
                IntCC::SignedGreaterThanOrEqual => sa >= sb,
            }
        };

        let is_pure_join_inst = |f: &crate::ir::Function, inst: Inst| -> bool {
            let results = f.dfg.inst_results(inst);
            if results.len() != 1 {
                return false;
            }
            let ty = f.dfg.value_type(results[0]);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                return false;
            }
            matches!(
                f.dfg.insts[inst].opcode(),
                Opcode::Iconst
                    | Opcode::Iadd
                    | Opcode::Isub
                    | Opcode::Band
                    | Opcode::Bor
                    | Opcode::Bxor
                    | Opcode::Bnot
                    | Opcode::Ishl
                    | Opcode::Ushr
                    | Opcode::Sshr
                    | Opcode::Uextend
                    | Opcode::Sextend
                    | Opcode::Ireduce
                    | Opcode::Icmp
                    | Opcode::Select
            )
        };

        let mut ever_threaded = false;
        for _round in 0..2 {
            if !self.cfg.is_valid() {
                self.compute_cfg();
            }
            if !self.domtree.is_valid() {
                self.compute_domtree();
            }
            self.compute_loop_analysis();

            let mut uses_of: SecondaryMap<Value, smallvec::SmallVec<[(Block, Inst); 4]>> =
                SecondaryMap::with_capacity(self.func.dfg.num_values());
            let mut in_edges: SecondaryMap<Block, smallvec::SmallVec<[(Block, Inst, usize); 4]>> =
                SecondaryMap::with_capacity(self.func.dfg.num_blocks());
            let mut pred_count: SecondaryMap<Block, u32> =
                SecondaryMap::with_capacity(self.func.dfg.num_blocks());
            let mut non_jmp_brif_target: SecondaryMap<Block, bool> =
                SecondaryMap::with_default(false);

            for b in self.func.layout.blocks() {
                if !self.domtree.is_reachable(b) {
                    continue;
                }
                for inst in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(inst) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        if !uses_of[rv].contains(&(b, inst)) {
                            uses_of[rv].push((b, inst));
                        }
                    }
                    let is_jb = matches!(
                        self.func.dfg.insts[inst],
                        InstructionData::Jump { .. } | InstructionData::Brif { .. }
                    );
                    for (slot, bc) in self.func.dfg.insts[inst]
                        .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)
                        .iter()
                        .enumerate()
                    {
                        let tb = bc.block(&self.func.dfg.value_lists);
                        pred_count[tb] = pred_count[tb].saturating_add(1);
                        if !is_jb || tb == b {
                            non_jmp_brif_target[tb] = true;
                        } else {
                            in_edges[tb].push((b, inst, slot));
                        }
                    }
                }
            }

            let proved_ne_at = |f: &crate::ir::Function,
                                domtree: &crate::dominator_tree::DominatorTree,
                                pred_cnt: &SecondaryMap<Block, u32>,
                                start_b: Block,
                                x_want: Value,
                                y_want: Value|
             -> bool {
                let rx = f.dfg.resolve_aliases(x_want);
                let ry = f.dfg.resolve_aliases(y_want);
                if rx == ry {
                    return false;
                }
                let mut cur = start_b;
                for _ in 0..6 {
                    let Some(idom_b) = domtree.idom(cur) else {
                        break;
                    };
                    if pred_cnt[cur] == 1
                        && let Some(term) = f.layout.last_inst(idom_b)
                        && let InstructionData::Brif {
                            arg: c_arg,
                            blocks: [bt, bf],
                            ..
                        } = f.dfg.insts[term]
                    {
                        let tb = bt.block(&f.dfg.value_lists);
                        let fb = bf.block(&f.dfg.value_lists);
                        if tb != fb && (cur == tb || cur == fb) {
                            let is_true = cur == tb;
                            let rc = f.dfg.resolve_aliases(c_arg);
                            if let Some(ci) = f.dfg.value_def(rc).inst()
                                && let InstructionData::IntCompare {
                                    opcode: Opcode::Icmp,
                                    cond: cc_d,
                                    args: [dx, dy],
                                } = f.dfg.insts[ci]
                            {
                                let rdx = f.dfg.resolve_aliases(dx);
                                let rdy = f.dfg.resolve_aliases(dy);
                                if (rdx == rx && rdy == ry) || (rdx == ry && rdy == rx) {
                                    let eff_cc = if is_true { cc_d } else { cc_d.complement() };
                                    if matches!(
                                        eff_cc,
                                        IntCC::NotEqual
                                            | IntCC::UnsignedLessThan
                                            | IntCC::UnsignedGreaterThan
                                            | IntCC::SignedLessThan
                                            | IntCC::SignedGreaterThan
                                    ) {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                    cur = idom_b;
                }
                false
            };

            let eval_region = |f: &crate::ir::Function,
                               domtree: &crate::dominator_tree::DominatorTree,
                               pred_cnt: &SecondaryMap<Block, u32>,
                               pred_b: Block,
                               j_params: &[Value],
                               edge_args: &[Value],
                               region_insts: &[Inst]|
             -> FxHashMap<Value, Sym> {
                let mut env: FxHashMap<Value, Sym> = FxHashMap::default();
                let seed_sym = |v: Value| -> Sym {
                    let rv = f.dfg.resolve_aliases(v);
                    let ty = f.dfg.value_type(rv);
                    if ty.is_int()
                        && !ty.is_vector()
                        && ty.bits() <= 64
                        && let Some(di) = f.dfg.value_def(rv).inst()
                    {
                        match f.dfg.insts[di] {
                            InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } => return Sym::Const((imm.bits() as u64) & ty_mask(ty)),
                            InstructionData::Binary {
                                opcode: Opcode::Isub,
                                args: [sx, sy],
                            } => {
                                return Sym::Sub(
                                    f.dfg.resolve_aliases(sx),
                                    f.dfg.resolve_aliases(sy),
                                );
                            }
                            _ => {}
                        }
                    }
                    Sym::Val(rv)
                };
                for (&jp, &ea) in j_params.iter().zip(edge_args.iter()) {
                    env.insert(jp, seed_sym(ea));
                }
                let lookup = |env: &FxHashMap<Value, Sym>, v: Value| -> Sym {
                    let rv = f.dfg.resolve_aliases(v);
                    if let Some(&s) = env.get(&rv) {
                        s
                    } else {
                        seed_sym(rv)
                    }
                };
                for &inst in region_insts {
                    let res = f.dfg.first_result(inst);
                    let ty = f.dfg.value_type(res);
                    let m = ty_mask(ty);
                    let sym = match f.dfg.insts[inst] {
                        InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm,
                        } => Sym::Const((imm.bits() as u64) & m),
                        InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: [a, b],
                        } => match (lookup(&env, a), lookup(&env, b)) {
                            (Sym::Const(ca), Sym::Const(cb)) => {
                                Sym::Const(ca.wrapping_add(cb) & m)
                            }
                            _ => Sym::Val(res),
                        },
                        InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: [a, b],
                        } => match (lookup(&env, a), lookup(&env, b)) {
                            (Sym::Const(ca), Sym::Const(cb)) => {
                                Sym::Const(ca.wrapping_sub(cb) & m)
                            }
                            (Sym::Val(va), Sym::Val(vb)) => Sym::Sub(va, vb),
                            _ => Sym::Val(res),
                        },
                        InstructionData::Binary {
                            opcode: Opcode::Band,
                            args: [a, b],
                        } => match (lookup(&env, a), lookup(&env, b)) {
                            (Sym::Const(ca), Sym::Const(cb)) => Sym::Const((ca & cb) & m),
                            _ => Sym::Val(res),
                        },
                        InstructionData::Binary {
                            opcode: Opcode::Bor,
                            args: [a, b],
                        } => match (lookup(&env, a), lookup(&env, b)) {
                            (Sym::Const(ca), Sym::Const(cb)) => Sym::Const((ca | cb) & m),
                            _ => Sym::Val(res),
                        },
                        InstructionData::Binary {
                            opcode: Opcode::Bxor,
                            args: [a, b],
                        } => match (lookup(&env, a), lookup(&env, b)) {
                            (Sym::Const(ca), Sym::Const(cb)) => Sym::Const((ca ^ cb) & m),
                            _ => Sym::Val(res),
                        },
                        InstructionData::Unary {
                            opcode: Opcode::Uextend | Opcode::Ireduce,
                            arg,
                        } => match lookup(&env, arg) {
                            Sym::Const(c) => Sym::Const(c & m),
                            _ => Sym::Val(res),
                        },
                        InstructionData::IntCompare {
                            opcode: Opcode::Icmp,
                            cond: cc,
                            args: [a, b],
                        } => {
                            let arg_ty = f.dfg.value_type(a);
                            match (lookup(&env, a), lookup(&env, b)) {
                                (Sym::Const(ca), Sym::Const(cb)) => {
                                    Sym::Const(u64::from(eval_intcc(cc, arg_ty, ca, cb)))
                                }
                                (Sym::Const(1), Sym::Sub(sx, sy))
                                    if cc == IntCC::UnsignedGreaterThan
                                        && proved_ne_at(f, domtree, pred_cnt, pred_b, sx, sy) =>
                                {
                                    Sym::Const(0)
                                }
                                (Sym::Sub(sx, sy), Sym::Const(1))
                                    if cc == IntCC::UnsignedLessThan
                                        && proved_ne_at(f, domtree, pred_cnt, pred_b, sx, sy) =>
                                {
                                    Sym::Const(0)
                                }
                                (Sym::Const(1), Sym::Sub(sx, sy))
                                    if cc == IntCC::UnsignedLessThanOrEqual
                                        && proved_ne_at(f, domtree, pred_cnt, pred_b, sx, sy) =>
                                {
                                    Sym::Const(1)
                                }
                                (Sym::Sub(sx, sy), Sym::Const(1))
                                    if cc == IntCC::UnsignedGreaterThanOrEqual
                                        && proved_ne_at(f, domtree, pred_cnt, pred_b, sx, sy) =>
                                {
                                    Sym::Const(1)
                                }
                                (Sym::Const(0), Sym::Sub(sx, sy))
                                | (Sym::Sub(sx, sy), Sym::Const(0))
                                    if matches!(cc, IntCC::Equal | IntCC::NotEqual)
                                        && proved_ne_at(f, domtree, pred_cnt, pred_b, sx, sy) =>
                                {
                                    Sym::Const(u64::from(cc == IntCC::NotEqual))
                                }
                                _ => Sym::Val(res),
                            }
                        }
                        _ => Sym::Val(res),
                    };
                    env.insert(res, sym);
                }
                env
            };

            let mut touched: SecondaryMap<Block, bool> = SecondaryMap::with_default(false);
            let blocks: Vec<Block> = self.func.layout.blocks().collect();
            let mut round_threaded = false;

            for j1 in blocks {
                if j1 == entry_block
                    || touched[j1]
                    || !self.domtree.is_reachable(j1)
                    || self.func.layout.is_cold(j1)
                    || self.loop_analysis.is_loop_header(j1).is_some()
                    || non_jmp_brif_target[j1]
                    || in_edges[j1].len() < 2
                    || in_edges[j1].len() > 16
                {
                    continue;
                }
                let j_params: smallvec::SmallVec<[Value; 2]> =
                    self.func.dfg.block_params(j1).iter().copied().collect();
                if j_params.is_empty()
                    || j_params.len() > 2
                    || j_params.iter().any(|&p| {
                        let ty = self.func.dfg.value_type(p);
                        !ty.is_int() || ty.is_vector() || ty.bits() > 64
                    })
                {
                    continue;
                }

                let j1_insts: smallvec::SmallVec<[Inst; 8]> =
                    self.func.layout.block_insts(j1).take(9).collect();
                if j1_insts.is_empty() || j1_insts.len() > 8 {
                    continue;
                }
                let j1_term = *j1_insts.last().unwrap();
                let InstructionData::Brif {
                    arg: cond1_raw,
                    blocks: [b1_t, b1_f],
                    ..
                } = self.func.dfg.insts[j1_term]
                else {
                    continue;
                };
                if !j1_insts[..j1_insts.len() - 1]
                    .iter()
                    .all(|&i| is_pure_join_inst(&self.func, i))
                {
                    continue;
                }
                let t1_b = b1_t.block(&self.func.dfg.value_lists);
                let f1_b = b1_f.block(&self.func.dfg.value_lists);
                if t1_b == j1 || f1_b == j1 || t1_b == f1_b {
                    continue;
                }

                let mut region_pure: smallvec::SmallVec<[Inst; 16]> = smallvec::SmallVec::new();
                region_pure.extend_from_slice(&j1_insts[..j1_insts.len() - 1]);

                let mut j2_info: Option<(Block, bool, Inst, Value, BlockCall, BlockCall)> = None;
                for (arm_is_true, cand_bc) in [(true, b1_t), (false, b1_f)] {
                    let cand_b = cand_bc.block(&self.func.dfg.value_lists);
                    if cand_b == entry_block
                        || touched[cand_b]
                        || self.func.layout.is_cold(cand_b)
                        || pred_count[cand_b] != 1
                        || !self.func.dfg.block_params(cand_b).is_empty()
                        || cand_bc.args(&self.func.dfg.value_lists).next().is_some()
                    {
                        continue;
                    }
                    let c_insts: smallvec::SmallVec<[Inst; 8]> =
                        self.func.layout.block_insts(cand_b).take(9).collect();
                    if c_insts.is_empty() || c_insts.len() > 8 {
                        continue;
                    }
                    let c_term = *c_insts.last().unwrap();
                    let InstructionData::Brif {
                        arg: cond2_raw,
                        blocks: [b2_t, b2_f],
                        ..
                    } = self.func.dfg.insts[c_term]
                    else {
                        continue;
                    };
                    if !c_insts[..c_insts.len() - 1]
                        .iter()
                        .all(|&i| is_pure_join_inst(&self.func, i))
                    {
                        continue;
                    }
                    let t2_b = b2_t.block(&self.func.dfg.value_lists);
                    let f2_b = b2_f.block(&self.func.dfg.value_lists);
                    if t2_b == j1 || f2_b == j1 || t2_b == cand_b || f2_b == cand_b || t2_b == f2_b {
                        continue;
                    }
                    region_pure.extend_from_slice(&c_insts[..c_insts.len() - 1]);
                    j2_info = Some((cand_b, arm_is_true, c_term, cond2_raw, b2_t, b2_f));
                    break;
                }

                let j2_opt = j2_info.map(|x| x.0);

                let mut region_defs: smallvec::SmallVec<[Value; 16]> = smallvec::SmallVec::new();
                region_defs.extend_from_slice(&j_params);
                for &ri in &region_pure {
                    region_defs.push(self.func.dfg.first_result(ri));
                }

                let mut candidates: smallvec::SmallVec<[(usize, Block, Inst, usize, Block, smallvec::SmallVec<[Value; 4]>); 4]> =
                    smallvec::SmallVec::new();
                let mut remaining_c2: smallvec::SmallVec<[Option<bool>; 4]> =
                    smallvec::SmallVec::new();

                let mut edges_valid = true;
                for (e_idx, &(pred_b, term_e, slot_e)) in in_edges[j1].iter().enumerate() {
                    if touched[pred_b] {
                        edges_valid = false;
                        break;
                    }
                    let bc = self.func.dfg.insts[term_e]
                        .branch_destination(&self.func.dfg.jump_tables, &self.func.dfg.exception_tables)[slot_e];
                    let mut edge_args: smallvec::SmallVec<[Value; 2]> = smallvec::SmallVec::new();
                    let mut has_const = false;
                    for a in bc.args(&self.func.dfg.value_lists) {
                        let BlockArg::Value(v) = a else {
                            edges_valid = false;
                            break;
                        };
                        let rv = self.func.dfg.resolve_aliases(v);
                        if let Some(di) = self.func.dfg.value_def(rv).inst()
                            && matches!(
                                self.func.dfg.insts[di],
                                InstructionData::UnaryImm {
                                    opcode: Opcode::Iconst,
                                    ..
                                }
                            )
                        {
                            has_const = true;
                        }
                        edge_args.push(rv);
                    }
                    if !edges_valid || edge_args.len() != j_params.len() {
                        edges_valid = false;
                        break;
                    }

                    let env = eval_region(
                        &self.func,
                        &self.domtree,
                        &pred_count,
                        pred_b,
                        &j_params,
                        &edge_args,
                        &region_pure,
                    );
                    let rc1 = self.func.dfg.resolve_aliases(cond1_raw);
                    let c1_const = match env.get(&rc1).copied() {
                        Some(Sym::Const(c)) => Some(c != 0),
                        _ => None,
                    };
                    let c2_const = if let Some((_, _, _, cond2_raw, _, _)) = j2_info {
                        let rc2 = self.func.dfg.resolve_aliases(cond2_raw);
                        match env.get(&rc2).copied() {
                            Some(Sym::Const(c)) => Some(c != 0),
                            _ => None,
                        }
                    } else {
                        None
                    };

                    let resolved_bc: Option<BlockCall> = match (c1_const, j2_info) {
                        (Some(c1), None) => Some(if c1 { b1_t } else { b1_f }),
                        (Some(c1), Some((_, j2_on_true, _, _, b2_t, b2_f))) => {
                            if c1 != j2_on_true {
                                Some(if c1 { b1_t } else { b1_f })
                            } else {
                                c2_const.map(|c2| if c2 { b2_t } else { b2_f })
                            }
                        }
                        _ => None,
                    };

                    if has_const && let Some(t_bc) = resolved_bc {
                        let target_b = t_bc.block(&self.func.dfg.value_lists);
                        let mut mapped_args: smallvec::SmallVec<[Value; 4]> =
                            smallvec::SmallVec::new();
                        let mut map_ok = true;
                        for a in t_bc.args(&self.func.dfg.value_lists) {
                            let BlockArg::Value(v) = a else {
                                map_ok = false;
                                break;
                            };
                            let rv = self.func.dfg.resolve_aliases(v);
                            if let Some(pos) = j_params.iter().position(|&jp| jp == rv) {
                                mapped_args.push(edge_args[pos]);
                            } else if region_defs.contains(&rv) {
                                map_ok = false;
                                break;
                            } else {
                                mapped_args.push(rv);
                            }
                        }
                        if map_ok {
                            candidates.push((e_idx, pred_b, term_e, slot_e, target_b, mapped_args));
                            continue;
                        }
                    }
                    remaining_c2.push(c2_const);
                }

                if !edges_valid || candidates.is_empty() {
                    continue;
                }
                // Keep at least one incoming edge on `j1` so `j1` and any
                // untaken arms dominated solely by `j1`/`j2` remain reachable
                // with unchanged dominators.
                if candidates.len() >= in_edges[j1].len() {
                    candidates.truncate(in_edges[j1].len() - 1);
                }
                if candidates.is_empty() {
                    continue;
                }

                let target_blocks: smallvec::SmallVec<[Block; 4]> =
                    candidates.iter().map(|c| c.4).collect();

                // Collect untaken arms whose sole CFG predecessor is `j1` or `j2`
                // and which no threaded edge targets; `j1` continues to dominate
                // everything dominated by these arms.
                let mut protected_roots: smallvec::SmallVec<[Block; 2]> = smallvec::SmallVec::new();
                let mut all_arms: smallvec::SmallVec<[Block; 4]> = smallvec::SmallVec::new();
                all_arms.push(t1_b);
                all_arms.push(f1_b);
                if let Some((_, _, _, _, b2_t, b2_f)) = j2_info {
                    all_arms.push(b2_t.block(&self.func.dfg.value_lists));
                    all_arms.push(b2_f.block(&self.func.dfg.value_lists));
                }
                for arm_b in all_arms {
                    if arm_b != j1
                        && Some(arm_b) != j2_opt
                        && pred_count[arm_b] == 1
                        && !target_blocks.contains(&arm_b)
                        && !protected_roots.contains(&arm_b)
                    {
                        protected_roots.push(arm_b);
                    }
                }

                // Check external uses of values defined in `{j1, j2}`; hoist
                // pure `j1` definitions whose operands already dominate `idom(j1)`
                // (e.g. `rem = end - idx` shared between back-to-back UTF-8
                // decode checks in `is_word_unicode_negate`).
                let idom_j1 = self.domtree.idom(j1);
                let mut hoist_insts: smallvec::SmallVec<[Inst; 2]> = smallvec::SmallVec::new();
                let mut dom_ok = true;

                for &def_v in &region_defs {
                    let mut needs_hoist = false;
                    for &(ub, _) in &uses_of[def_v] {
                        if ub == j1 || Some(ub) == j2_opt {
                            continue;
                        }
                        let protected = protected_roots
                            .iter()
                            .any(|&pr| self.domtree.block_dominates(pr, ub));
                        if !protected {
                            needs_hoist = true;
                            break;
                        }
                    }
                    if !needs_hoist {
                        continue;
                    }
                    let Some(idom_b) = idom_j1 else {
                        dom_ok = false;
                        break;
                    };
                    if self.loop_analysis.loop_level(idom_b).level()
                        > self.loop_analysis.loop_level(j1).level()
                    {
                        dom_ok = false;
                        break;
                    }
                    let Some(def_inst) = self.func.dfg.value_def(def_v).inst() else {
                        dom_ok = false;
                        break;
                    };
                    if self.func.layout.inst_block(def_inst) != Some(j1)
                        || matches!(self.func.dfg.insts[def_inst].opcode(), Opcode::Icmp | Opcode::Select)
                    {
                        dom_ok = false;
                        break;
                    }
                    let args_dom = self.func.dfg.inst_values(def_inst).all(|av| {
                        let rav = self.func.dfg.resolve_aliases(av);
                        if region_defs.contains(&rav) {
                            return false;
                        }
                        let def_b = match self.func.dfg.value_def(rav) {
                            crate::ir::ValueDef::Result(di, _) => self.func.layout.inst_block(di),
                            crate::ir::ValueDef::Param(pb, _) => Some(pb),
                            crate::ir::ValueDef::Union(_, _) => None,
                        };
                        def_b.is_some_and(|db| self.domtree.block_dominates(db, idom_b))
                    });
                    if !args_dom {
                        dom_ok = false;
                        break;
                    }
                    if !hoist_insts.contains(&def_inst) {
                        hoist_insts.push(def_inst);
                    }
                }
                if !dom_ok {
                    continue;
                }

                if !hoist_insts.is_empty() {
                    let idom_b = idom_j1.unwrap();
                    let Some(idom_term) = self.func.layout.last_inst(idom_b) else {
                        continue;
                    };
                    for h_inst in hoist_insts {
                        self.func.layout.remove_inst(h_inst);
                        self.func.layout.insert_inst(h_inst, idom_term);
                    }
                }

                let mut threaded_indices: smallvec::SmallVec<[usize; 4]> =
                    smallvec::SmallVec::new();
                for &(e_idx, pred_b, term_e, slot_e, target_b, ref mapped_args) in &candidates {
                    let dfg = &mut self.func.dfg;
                    let new_bc = BlockCall::new(
                        target_b,
                        mapped_args.iter().copied().map(BlockArg::Value),
                        &mut dfg.value_lists,
                    );
                    let dests = dfg.insts[term_e]
                        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                    dests[slot_e] = new_bc;
                    touched[pred_b] = true;
                    touched[target_b] = true;
                    threaded_indices.push(e_idx);
                }

                // If `j2` exists and every unthreaded incoming edge to `j1`
                // resolves `j2`'s branch condition to the same constant arm,
                // fold `j2`'s `Brif` to an unconditional `Jump` as well.
                if let Some((j2_b, _, j2_term, _, b2_t, b2_f)) = j2_info {
                    touched[j2_b] = true;
                    touched[b2_t.block(&self.func.dfg.value_lists)] = true;
                    touched[b2_f.block(&self.func.dfg.value_lists)] = true;
                    if threaded_indices.len() + remaining_c2.len() == in_edges[j1].len()
                        && !remaining_c2.is_empty()
                        && let Some(first_c2) = remaining_c2[0]
                        && remaining_c2.iter().all(|&c| c == Some(first_c2))
                    {
                        let keep_bc = if first_c2 { b2_t } else { b2_f };
                        let keep_b = keep_bc.block(&self.func.dfg.value_lists);
                        let keep_args: Vec<BlockArg> =
                            keep_bc.args(&self.func.dfg.value_lists).collect();
                        {
                            let mut cur = FuncCursor::new(&mut self.func).at_inst(j2_term);
                            cur.ins().jump(keep_b, &keep_args);
                        }
                        self.func.layout.remove_inst(j2_term);
                        self.func.layout.clear_unlikely_arm(j2_b);
                    }
                }

                touched[t1_b] = true;
                touched[f1_b] = true;
                touched[j1] = true;
                round_threaded = true;
                ever_threaded = true;
            }

            if !round_threaded {
                break;
            }
            self.func.dfg.resolve_all_aliases();
            self.loop_analysis.clear();
            self.compute_cfg();
            self.compute_domtree();
        }

        if ever_threaded {
            let mut use_count: SecondaryMap<Value, u32> =
                SecondaryMap::with_capacity(self.func.dfg.num_values());
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(inst) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        use_count[rv] = use_count[rv].saturating_add(1);
                    }
                }
            }
            let all_blocks: Vec<Block> = self.func.layout.blocks().collect();
            for b in all_blocks {
                let mut cur_opt = self.func.layout.last_inst(b);
                while let Some(inst) = cur_opt {
                    let prev = self.func.layout.prev_inst(inst);
                    if matches!(
                        self.func.dfg.insts[inst].opcode(),
                        Opcode::Iconst | Opcode::Icmp
                    ) {
                        let r = self.func.dfg.first_result(inst);
                        if use_count[r] == 0 {
                            let args: smallvec::SmallVec<[Value; 2]> =
                                self.func.dfg.inst_values(inst).collect();
                            for v in args {
                                let rv = self.func.dfg.resolve_aliases(v);
                                use_count[rv] = use_count[rv].saturating_sub(1);
                            }
                            self.func.layout.remove_inst(inst);
                        }
                    }
                    cur_opt = prev;
                }
            }
        }
    }

    /// PLIRON (`PLIRON_AFFINE_SELECT`, default on, `=0` off): collapse sibling
    /// constant-arm integer `select(cond, K_t, K_f)` instructions in the same
    /// block into affine projections `(base_sel << sh) + offset` (`sh in 0..=3`)
    /// of a zero-anchored `base_sel = select(cond, A, 0)` (or `select(cond, 0, A)`).
    /// Unrolled slice binary searches (`regex_syntax::try_is_word_character`)
    /// constant-fold `base = select(cmp0, half, 0)`, `mid = base + quarter`,
    /// and `off = mid << 3` into three separate 64-bit constant `select`s
    /// (three `cmov`s from `.text` constant-pool memory + an unfused 3-use
    /// `icmp` load); restoring the affine relation collapses all three into one
    /// `select`, a free SIB `disp(base, idx, 8)` addressing mode, and one `lea`.
    fn affine_const_select_cse(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::condcodes::{CondCode, IntCC};
        use crate::ir::{Inst, InstBuilder, InstructionData, Opcode, Type, Value};
        use crate::FxHashMap;
        use cranelift_entity::SecondaryMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_AFFINE_SELECT").as_deref() != Ok("0")) {
            return;
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        enum CmpOpnd {
            Val(Value),
            Const(u64),
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum CanonCond {
            Raw(Value),
            Icmp(IntCC, CmpOpnd, CmpOpnd),
        }

        let iconst_masked = |f: &crate::ir::Function, v: Value, ty: Type| -> Option<u64> {
            let rv = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(rv).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    let mask = if ty.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << ty.bits()) - 1
                    };
                    Some((imm.bits() as u64) & mask)
                }
                _ => None,
            }
        };

        let cmp_opnd_of = |f: &crate::ir::Function, v: Value| -> CmpOpnd {
            let rv = f.dfg.resolve_aliases(v);
            let ty = f.dfg.value_type(rv);
            if ty.is_int()
                && !ty.is_vector()
                && ty.bits() <= 64
                && let Some(k) = iconst_masked(f, rv, ty)
            {
                return CmpOpnd::Const(k);
            }
            CmpOpnd::Val(rv)
        };

        let is_canon_cc = |cc: IntCC| -> bool {
            matches!(
                cc,
                IntCC::Equal
                    | IntCC::SignedLessThan
                    | IntCC::SignedGreaterThan
                    | IntCC::UnsignedLessThan
                    | IntCC::UnsignedGreaterThan
            )
        };

        let canon_cond_of = |f: &crate::ir::Function, cond: Value| -> (CanonCond, Value, bool) {
            let rcond = f.dfg.resolve_aliases(cond);
            if let Some(di) = f.dfg.value_def(rcond).inst()
                && let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: mut cc,
                    args: [a, b],
                } = f.dfg.insts[di]
            {
                let mut oa = cmp_opnd_of(f, a);
                let mut ob = cmp_opnd_of(f, b);
                if ob < oa {
                    core::mem::swap(&mut oa, &mut ob);
                    cc = cc.swap_args();
                }
                if is_canon_cc(cc) {
                    return (CanonCond::Icmp(cc, oa, ob), rcond, false);
                }
                return (CanonCond::Icmp(cc.complement(), oa, ob), rcond, true);
            }
            (CanonCond::Raw(rcond), rcond, false)
        };

        let mut any_changed = false;
        let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
        for b in blocks {
            let mut groups: FxHashMap<
                (CanonCond, Type),
                smallvec::SmallVec<[(Inst, Value, u64, u64, Value, bool); 4]>,
            > = FxHashMap::default();
            let mut group_keys: smallvec::SmallVec<[(CanonCond, Type); 4]> =
                smallvec::SmallVec::new();

            for inst in self.func.layout.block_insts(b) {
                let InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [cond, t_arg, f_arg],
                } = self.func.dfg.insts[inst]
                else {
                    continue;
                };
                let res = self.func.dfg.first_result(inst);
                let ty = self.func.dfg.value_type(res);
                if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                    continue;
                }
                let (Some(kt_raw), Some(kf_raw)) = (
                    iconst_masked(&self.func, t_arg, ty),
                    iconst_masked(&self.func, f_arg, ty),
                ) else {
                    continue;
                };
                let (cc_key, rcond, inv) = canon_cond_of(&self.func, cond);
                let (kt, kf) = if inv {
                    (kf_raw, kt_raw)
                } else {
                    (kt_raw, kf_raw)
                };
                let key = (cc_key, ty);
                let ent = groups.entry(key).or_insert_with(|| {
                    group_keys.push(key);
                    smallvec::SmallVec::new()
                });
                if ent.len() < 8 {
                    ent.push((inst, res, kt, kf, rcond, inv));
                }
            }

            for key in group_keys {
                let (_, ty) = key;
                let items = &groups[&key];
                if items.len() < 2 {
                    continue;
                }
                let ty_mask = if ty.bits() == 64 {
                    u64::MAX
                } else {
                    (1u64 << ty.bits()) - 1
                };
                let Some((base_idx, &(_, _, base_t, base_f, _, _))) = items
                    .iter()
                    .enumerate()
                    .find(|&(_, &(_, _, kt, kf, _, _))| (kf == 0 && kt != 0) || (kt == 0 && kf != 0))
                else {
                    continue;
                };
                let zero_on_false = base_f == 0;
                let delta_base = if zero_on_false { base_t } else { base_f };

                let match_shift = |kt: u64, kf: u64| -> Option<Option<u32>> {
                    let (arm_nz, arm_z) = if zero_on_false { (kt, kf) } else { (kf, kt) };
                    let diff = arm_nz.wrapping_sub(arm_z) & ty_mask;
                    if diff == 0 {
                        return Some(None);
                    }
                    for s in 0..=3u32 {
                        if s < u32::from(ty.bits()) && ((delta_base << s) & ty_mask) == diff {
                            return Some(Some(s));
                        }
                    }
                    None
                };

                let has_sibling = items
                    .iter()
                    .enumerate()
                    .any(|(i, &(_, _, kt, kf, _, _))| i != base_idx && match_shift(kt, kf).is_some());
                if !has_sibling {
                    continue;
                }

                let (first_inst, _, _, _, cond0, inv0) = items[0];
                let need_inv = !zero_on_false;
                let base_sel = {
                    let mut cur = FuncCursor::new(&mut self.func).at_inst(first_inst);
                    if inv0 == need_inv {
                        let ct = cur.ins().iconst(ty, delta_base as i64);
                        let cf = cur.ins().iconst(ty, 0);
                        cur.ins().select(cond0, ct, cf)
                    } else if let Some(di0) = cur.func.dfg.value_def(cond0).inst()
                        && let InstructionData::IntCompare {
                            opcode: Opcode::Icmp,
                            cond: cc0,
                            args: [x0, y0],
                        } = cur.func.dfg.insts[di0]
                    {
                        let c_flip = cur.ins().icmp(cc0.complement(), x0, y0);
                        let ct = cur.ins().iconst(ty, delta_base as i64);
                        let cf = cur.ins().iconst(ty, 0);
                        cur.ins().select(c_flip, ct, cf)
                    } else {
                        let ct = cur.ins().iconst(ty, 0);
                        let cf = cur.ins().iconst(ty, delta_base as i64);
                        cur.ins().select(cond0, ct, cf)
                    }
                };

                for (i, &(inst_i, res_i, kt, kf, _, _)) in items.iter().enumerate() {
                    if i == base_idx {
                        self.func.layout.remove_inst(inst_i);
                        self.func.dfg.detach_inst_results(inst_i);
                        self.func.dfg.change_to_alias(res_i, base_sel);
                        any_changed = true;
                        continue;
                    }
                    let Some(sh_opt) = match_shift(kt, kf) else {
                        continue;
                    };
                    let (_, arm_z) = if zero_on_false { (kt, kf) } else { (kf, kt) };
                    let rep = {
                        let mut cur = FuncCursor::new(&mut self.func).at_inst(inst_i);
                        match sh_opt {
                            None => cur.ins().iconst(ty, arm_z as i64),
                            Some(sh) => {
                                let scaled = if sh == 0 {
                                    base_sel
                                } else {
                                    let sv = cur.ins().iconst(ty, i64::from(sh));
                                    cur.ins().ishl(base_sel, sv)
                                };
                                if arm_z == 0 {
                                    scaled
                                } else {
                                    let zv = cur.ins().iconst(ty, arm_z as i64);
                                    cur.ins().iadd(scaled, zv)
                                }
                            }
                        }
                    };
                    self.func.layout.remove_inst(inst_i);
                    self.func.dfg.detach_inst_results(inst_i);
                    self.func.dfg.change_to_alias(res_i, rep);
                    any_changed = true;
                }
            }
        }

        if any_changed {
            self.func.dfg.resolve_all_aliases();
            let mut use_count: SecondaryMap<Value, u32> =
                SecondaryMap::with_capacity(self.func.dfg.num_values());
            for b in self.func.layout.blocks() {
                for inst in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(inst) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        use_count[rv] = use_count[rv].saturating_add(1);
                    }
                }
            }
            let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
            for b in blocks {
                let mut cur_opt = self.func.layout.last_inst(b);
                while let Some(inst) = cur_opt {
                    let prev = self.func.layout.prev_inst(inst);
                    if matches!(
                        self.func.dfg.insts[inst].opcode(),
                        Opcode::Iconst | Opcode::Icmp
                    ) {
                        let r = self.func.dfg.first_result(inst);
                        if use_count[r] == 0 {
                            let args: smallvec::SmallVec<[Value; 2]> =
                                self.func.dfg.inst_values(inst).collect();
                            for v in args {
                                let rv = self.func.dfg.resolve_aliases(v);
                                use_count[rv] = use_count[rv].saturating_sub(1);
                            }
                            self.func.layout.remove_inst(inst);
                        }
                    }
                    cur_opt = prev;
                }
            }
        }
    }

    /// PLIRON (`PLIRON_DEDUP_ADJ_ALU`, default on, `=0` off): eliminate
    /// rematerialized 1-register-operand integer ALU instructions (`iadd`,
    /// `isub`, `band`, `bor`, `bxor`, `bnot`) in a direct single-predecessor
    /// successor block `S` when `P` already computed the identical operation
    /// after its last call and before any call in `S` (such as the duplicate
    /// `lea -0x30(%rdi), %ecx` right after `lea -0x30(%rdi), %eax` in
    /// `regex_syntax::try_is_word_character`).
    fn dedup_single_pred_alu(&mut self) {
        use crate::ir::{Block, Inst, InstructionData, Opcode, Type, Value};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_DEDUP_ADJ_ALU").as_deref() != Ok("0")) {
            return;
        }
        if !self.cfg.is_valid() {
            self.compute_cfg();
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        enum Opnd {
            None,
            Val(Value),
            Const(u64),
        }

        let opnd_of = |f: &crate::ir::Function, v: Value, ty: Type| -> Opnd {
            let rv = f.dfg.resolve_aliases(v);
            if let Some(di) = f.dfg.value_def(rv).inst()
                && let InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } = f.dfg.insts[di]
            {
                let mask = if ty.bits() == 64 {
                    u64::MAX
                } else {
                    (1u64 << ty.bits()) - 1
                };
                return Opnd::Const((imm.bits() as u64) & mask);
            }
            Opnd::Val(rv)
        };

        let alu_key =
            |f: &crate::ir::Function, inst: Inst| -> Option<(Opcode, Type, Opnd, Opnd)> {
                let results = f.dfg.inst_results(inst);
                if results.len() != 1 {
                    return None;
                }
                let ty = f.dfg.value_type(results[0]);
                if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                    return None;
                }
                match f.dfg.insts[inst] {
                    InstructionData::Binary {
                        opcode:
                            op @ (Opcode::Iadd
                            | Opcode::Isub
                            | Opcode::Band
                            | Opcode::Bor
                            | Opcode::Bxor),
                        args: [a, b],
                    } => {
                        let mut oa = opnd_of(f, a, ty);
                        let mut ob = opnd_of(f, b, ty);
                        if matches!(oa, Opnd::Const(_)) && matches!(ob, Opnd::Const(_)) {
                            return None;
                        }
                        if matches!(op, Opcode::Iadd | Opcode::Band | Opcode::Bor | Opcode::Bxor)
                            && ob < oa
                        {
                            core::mem::swap(&mut oa, &mut ob);
                        }
                        Some((op, ty, oa, ob))
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Bnot,
                        arg,
                    } => {
                        let oa = opnd_of(f, arg, ty);
                        if matches!(oa, Opnd::Const(_)) {
                            return None;
                        }
                        Some((Opcode::Bnot, ty, oa, Opnd::None))
                    }
                    _ => None,
                }
            };

        let entry_block = self.func.layout.entry_block();
        let blocks: Vec<Block> = self.func.layout.blocks().collect();
        let mut any_deduped = false;

        for p in blocks {
            let mut single_pred_succs: smallvec::SmallVec<[Block; 2]> =
                smallvec::SmallVec::new();
            for s in self.cfg.succ_iter(p) {
                if s != p
                    && Some(s) != entry_block
                    && !single_pred_succs.contains(&s)
                    && self.cfg.pred_iter(s).all(|pred| pred.block == p)
                {
                    single_pred_succs.push(s);
                }
            }
            if single_pred_succs.is_empty() {
                continue;
            }

            let mut tail_insts: smallvec::SmallVec<[Inst; 8]> = smallvec::SmallVec::new();
            let mut cur_opt = self.func.layout.last_inst(p);
            let mut steps = 0usize;
            while let Some(inst_p) = cur_opt {
                if self.func.dfg.insts[inst_p].opcode().is_call() {
                    break;
                }
                tail_insts.push(inst_p);
                steps += 1;
                if steps >= 10 {
                    break;
                }
                cur_opt = self.func.layout.prev_inst(inst_p);
            }
            let mut avail: FxHashMap<(Opcode, Type, Opnd, Opnd), Value> = FxHashMap::default();
            for &inst_p in tail_insts.iter().rev() {
                if let Some(k) = alu_key(&self.func, inst_p) {
                    let res_p = self
                        .func
                        .dfg
                        .resolve_aliases(self.func.dfg.first_result(inst_p));
                    avail.entry(k).or_insert(res_p);
                }
            }
            if avail.is_empty() {
                continue;
            }

            for s in single_pred_succs {
                let mut s_head: smallvec::SmallVec<[Inst; 8]> = smallvec::SmallVec::new();
                for inst_s in self.func.layout.block_insts(s) {
                    if self.func.dfg.insts[inst_s].opcode().is_call() {
                        break;
                    }
                    s_head.push(inst_s);
                    if s_head.len() >= 10 {
                        break;
                    }
                }
                for inst_s in s_head {
                    if let Some(k) = alu_key(&self.func, inst_s)
                        && let Some(&res_p) = avail.get(&k)
                    {
                        let res_s = self.func.dfg.first_result(inst_s);
                        self.func.layout.remove_inst(inst_s);
                        self.func.dfg.detach_inst_results(inst_s);
                        self.func.dfg.change_to_alias(res_s, res_p);
                        any_deduped = true;
                    }
                }
            }
        }

        if any_deduped {
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON: cursor-bump hoisting for post-index fusion.
    ///
    /// In a split-block loop the `iadd p, k` advancing a cursor often
    /// sits in the latch while `p` — a block param of the header — is
    /// the load/store base there. The bump is the base's only use past
    /// the memory op, so the base stays live across the edge and
    /// `ldr [x],#k` can't fire. Pulling the bump to just before the
    /// header's terminator makes the base dead after the memory op.
    /// The inst is pure and `p` dominates its original site, so the
    /// move is semantics-preserving whenever the header dominates the
    /// site — which also keeps the result dominating all of its uses
    /// (they're dominated by the original block). Runs after the
    /// egraph because its elaborator sinks pure insts toward their
    /// uses and would undo the placement.
    fn bump_hoist(&mut self, x64: bool) {
        use crate::ir::{Block, Inst, InstructionData, Opcode, Value, ValueDef};
        use crate::{FxHashMap, FxHashSet};

        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static POSTIDX_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| {
            std::env::var_os("PLIRON_BUMPHOIST").is_none_or(|v| v != "0")
        }) {
            return;
        }

        // PLIRON: per-phase enables (2026-11-30). The pass does three
        // separable things: phase 1 HOIST moves the latch's cursor bump
        // `iadd p,k` into the header; phase 2a FOLD merges duplicate
        // copies of the same bump (in the header, and the elaborator's
        // per-successor copies in dominated blocks — including the
        // latch's own) into one; phase 2b REMAT rewrites remaining uses
        // of the base `p` to `q ∓ k` recomputed in the using block.
        // Hoist and remat exist for the aarch64 post-index fusion: the
        // remat spends an `add/sub` per use to drop the base's live
        // range, which only pays when the memory op then fuses the
        // bump. x64 has no post-index mode — there both are pure loss
        // (arrayvec find_all, +2 insts/element) — while the fold is a
        // pure instruction-count win on any ISA (sortw's insertion-sort
        // shift loops: the latch bump and the egraph's header copy
        // merge into one add per element moved).
        // `PLIRON_BUMPHOIST` set non-zero forces every phase on (the
        // pre-split behavior). Per-phase overrides
        // `PLIRON_BUMPHOIST_HOIST` / `_FOLD` / `_REMAT` beat the arch
        // defaults. Defaults: hoist/remat on everywhere but x64; fold
        // on everywhere but x64 (the x64 flip is measured separately —
        // target/x64misc-report.md).
        static PHASES: std::sync::OnceLock<(Option<bool>, Option<bool>, Option<bool>, bool)> =
            std::sync::OnceLock::new();
        let &(h_env, f_env, r_env, forced) = PHASES.get_or_init(|| {
            (
                std::env::var_os("PLIRON_BUMPHOIST_HOIST").map(|v| v != "0"),
                std::env::var_os("PLIRON_BUMPHOIST_FOLD").map(|v| v != "0"),
                std::env::var_os("PLIRON_BUMPHOIST_REMAT").map(|v| v != "0"),
                std::env::var_os("PLIRON_BUMPHOIST").is_some_and(|v| v != "0"),
            )
        });
        let do_hoist = forced || h_env.unwrap_or(!x64);
        let do_fold = forced || f_env.unwrap_or(!x64);
        let do_remat = forced || r_env.unwrap_or(!x64);
        if !do_hoist && !do_fold && !do_remat {
            return;
        }

        // Params used as a load/store base in their own block.
        // PLIRON (`PLIRON_BUMPHOIST_LOOPONLY`, default on since 2026-11-22;
        // `=0` the old rule): params of blocks inside loops only. Entry params qualified too: lol_html's
        // `handle_end_tag_hint` kept `self + 481` and rebuilt `self` as
        // `x21 - 481` before each of five uses.
        static LOOPONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let looponly = *LOOPONLY.get_or_init(|| std::env::var("PLIRON_BUMPHOIST_LOOPONLY").as_deref() != Ok("0"));
        if looponly {
            self.compute_loop_analysis();
        }
        let mut membase: FxHashMap<crate::ir::Value, crate::ir::Block> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            let params = self.func.dfg.block_params(b);
            if params.is_empty() {
                continue;
            }
            if looponly && self.loop_analysis.innermost_loop(b).is_none() {
                continue;
            }
            for i in self.func.layout.block_insts(b) {
                let a = match self.func.dfg.insts[i] {
                    InstructionData::Load { arg, .. }
                    | InstructionData::LoadNoOffset { arg, .. } => Some(arg),
                    InstructionData::Store { args, .. }
                    | InstructionData::StoreNoOffset { args, .. } => Some(args[1]),
                    _ => None,
                };
                let Some(a) = a else { continue };
                let a = self.func.dfg.resolve_aliases(a);
                if params.contains(&a) {
                    membase.insert(a, b);
                }
            }
        }
        if membase.is_empty() {
            return;
        }
        // PLIRON: `PLIRON_BUMPHOIST_INLOOP` (default on since 2026-11-20,
        // `=0` off): weigh the fusion
        // against the base's other reads in blocks every trip of the loop it
        // heads runs (they dominate each latch; not other constant bumps).
        // Fused, each such block pays phase 2's remat `sub`; unfused, the
        // bump stays in its latch, which costs a jump when the bump was all
        // that block held. A base with more such blocks than that is left
        // alone by both phases: brotli's `nodes[i + 1]` pointer IV is read
        // in two (`ldr [x4], #20`, then `sub x0, x4, #20` in each; hoisted
        // without the fusion the bump spilled), pulldown-cmark's byte cursor
        // in one, its end test, with a latch of `add; b` (+109k jumps when
        // it was left alone). One pass over the function.
        static INLOOP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let mut inloop_keep: FxHashSet<Value> = FxHashSet::default();
        let mut useblk: FxHashMap<Value, Vec<Block>> = FxHashMap::default();
        if *INLOOP.get_or_init(|| {
            std::env::var_os("PLIRON_BUMPHOIST_INLOOP").is_none_or(|v| v != "0")
        }) {
            self.compute_loop_analysis();
            let la = &self.loop_analysis;
            let mut latches_of: FxHashMap<Block, Vec<Block>> = FxHashMap::default();
            for bb in self.func.layout.blocks() {
                if self.func.layout.is_cold(bb) {
                    continue;
                }
                for i in self.func.layout.block_insts(bb) {
                    let const_bump = match self.func.dfg.insts[i] {
                        InstructionData::Binary { opcode: Opcode::Iadd | Opcode::Isub, args } => {
                            args.iter().any(|&a| {
                                self.func.dfg.value_def(self.func.dfg.resolve_aliases(a)).inst().is_some_and(
                                    |ci| matches!(self.func.dfg.insts[ci], InstructionData::UnaryImm { opcode: Opcode::Iconst, .. }),
                                )
                            })
                        }
                        _ => false,
                    };
                    if const_bump {
                        continue;
                    }
                    for v in self.func.dfg.inst_values(i) {
                        let v = self.func.dfg.resolve_aliases(v);
                        let Some(&h) = membase.get(&v) else { continue };
                        if h == bb || useblk.get(&v).is_some_and(|u| u.last() == Some(&bb)) {
                            continue;
                        }
                        if let Some(lp) = la.innermost_loop(h)
                            && la.loop_header(lp) == h
                            && la.is_in_loop(bb, lp)
                        {
                            // Only a block every trip runs (it dominates
                            // each latch): a use in a conditional arm is
                            // paid on that arm's trips only, and keeping
                            // the bump in the latch costs that block's
                            // jump on every trip (pulldown-cmark +0.2%).
                            let latches = latches_of.entry(h).or_insert_with(|| {
                                self.cfg
                                    .pred_iter(h)
                                    .map(|pr| pr.block)
                                    .filter(|&pb| la.is_in_loop(pb, lp))
                                    .collect::<Vec<Block>>()
                            });
                            if !latches.is_empty()
                                && latches.iter().all(|&l| self.domtree.block_dominates(bb, l))
                            {
                                useblk.entry(v).or_default().push(bb);
                            }
                        }
                    }
                }
            }
        }
        // Bump candidates: `iadd p,k`/`isub p,k` outside `p`'s block,
        // `k` a small constant that fits the post-index immediate.
        let mut cand: Vec<(crate::ir::Inst, crate::ir::Block)> = Vec::new();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                let InstructionData::Binary { opcode, args } = self.func.dfg.insts[i] else {
                    continue;
                };
                let comm = opcode == Opcode::Iadd;
                if !comm && opcode != Opcode::Isub {
                    continue;
                }
                for side in 0..2 {
                    if side == 1 && !comm {
                        break;
                    }
                    let x = self.func.dfg.resolve_aliases(args[side]);
                    let Some(&h) = membase.get(&x) else { continue };
                    let okc = self
                        .func
                        .dfg
                        .value_def(self.func.dfg.resolve_aliases(args[1 - side]))
                        .inst()
                        .is_some_and(|ci| {
                            matches!(
                                self.func.dfg.insts[ci],
                                InstructionData::UnaryImm {
                                    opcode: Opcode::Iconst,
                                    imm,
                                } if (-256..=255).contains(&imm.bits())
                            )
                        });
                    if h == b || !okc {
                        continue;
                    }
                    if let Some(u) = useblk.get(&x) {
                        // The latch empties when the bump moves out: only
                        // constants and a jump stay.
                        let empties = self.func.layout.block_insts(b).all(|j| {
                            j == i
                                || matches!(self.func.dfg.insts[j], InstructionData::UnaryImm { opcode: Opcode::Iconst, .. })
                                || self.func.dfg.insts[j].opcode() == Opcode::Jump
                        });
                        if u.len() > 1 + usize::from(empties) {
                            inloop_keep.insert(x);
                            continue;
                        }
                    }
                    cand.push((i, h));
                    break;
                }
            }
        }
        if cand.is_empty() {
            return;
        }
        let mut moved = 0;
        if !do_hoist {
            // The scan above still ran: it populates `inloop_keep`, the
            // cost-model set phase 2's remat also honors.
            cand.clear();
        }
        for (i, h) in cand {
            let b = self.func.layout.inst_block(i).unwrap();
            // `h` must dominate the site so the moved read of `p` sees
            // the same value; `h` then also dominates every use of the
            // result.
            if !self.domtree.block_dominates(h, b) {
                continue;
            }
            // Only the cursor bump belongs in `h`: its result feeds the
            // next iteration's base, so it shows up in the site's
            // terminator args. Other bumps on the same base (`p+2` on a
            // cold decode path) would compute unconditionally in `h` —
            // leave them so phase 2 remats their base operand in `b`.
            let res = self.func.dfg.first_result(i);
            let feeds_edge = self
                .func
                .layout
                .last_inst(b)
                .is_some_and(|t| {
                    self.func
                        .dfg
                        .inst_values(t)
                        .any(|v| self.func.dfg.resolve_aliases(v) == res)
                });
            if !feeds_edge {
                continue;
            }
            // The constant operand must reach the new position too. The
            // egraph's elaborator sinks `iconst`s into their use blocks —
            // a copy placed at the hoist point is free to remat.
            let InstructionData::Binary { args, .. } = self.func.dfg.insts[i] else {
                continue;
            };
            let c = if membase.contains_key(&self.func.dfg.resolve_aliases(args[0])) {
                args[1]
            } else {
                args[0]
            };
            let mut c_remat: Option<(i64, crate::ir::Type)> = None;
            let okc = match self.func.dfg.value_def(self.func.dfg.resolve_aliases(c)) {
                ValueDef::Result(ci, _) => {
                    let reaches = self
                        .func
                        .layout
                        .inst_block(ci)
                        .is_some_and(|cb| cb == h || self.domtree.block_dominates(cb, h));
                    if reaches {
                        true
                    } else {
                        match self.func.dfg.insts[ci] {
                            InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } => {
                                c_remat =
                                    Some((imm.bits(), self.func.dfg.value_type(
                                        self.func.dfg.first_result(ci),
                                    )));
                                true
                            }
                            _ => false,
                        }
                    }
                }
                ValueDef::Param(cb, _) => self.domtree.block_dominates(cb, h),
                _ => false,
            };
            if !okc {
                continue;
            }
            let Some(t) = self.func.layout.last_inst(h) else {
                continue;
            };
            if let Some((k, ty)) = c_remat {
                let ci = self.func.dfg.make_inst(InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm: k.into(),
                });
                self.func.dfg.make_inst_results(ci, ty);
                let cv = self.func.dfg.first_result(ci);
                self.func.layout.insert_inst(ci, t);
                let dfg = &mut self.func.dfg;
                dfg.insts[i].map_values(
                    &mut dfg.value_lists,
                    &mut dfg.jump_tables,
                    &mut dfg.exception_tables,
                    |v| if v == c { cv } else { v },
                );
            }
            self.func.layout.remove_inst(i);
            self.func.layout.insert_inst(i, t);
            moved += 1;
        }

        // Phase 2: leave the base param dead after its memory op.
        //
        // The fused `ldr [x],#k` only pays off when nothing else still
        // needs the pre-bump value: any later use in `h` or in another
        // block keeps the base's vreg live and blocks fusion. The
        // egraph tends to place its own copy of `iadd p,k` in `h` (its
        // result feeds cold successors), so first fold duplicate bumps
        // into one. Then rewrite every other use of `p` to a remat
        // `isub q,k`/`iadd q,k` placed in the using block — an extra
        // `sub x,#k` on paths that leave the loop, in exchange for
        // dropping a live range from the whole loop.
        let mut remats = 0;
        let mut aliased = false;
        for (&p, &h) in membase.iter() {
            // The cost model weighs blocks that would pay the remat
            // `sub` every trip — with neither hoist nor remat active
            // there is nothing to weigh: the bare dup fold is a pure
            // win for any base, cost-model or not.
            if inloop_keep.contains(&p) && (do_hoist || do_remat) {
                continue;
            }
            if !do_fold && !do_remat {
                continue;
            }
            let mut kept: Option<(Inst, Value, i64, bool)> = None;
            let mut dups: Vec<Inst> = Vec::new();
            // PLIRON (`PLIRON_BUMPHOIST_CURSOR`): the kept bump is the
            // cursor step, one whose `(k, sub)` an edge into `h` passes as
            // `p`'s next value. Without the test the first constant offset
            // of `p` in `h` won, a plain address (`p - 16` for a store in
            // core's `partition_lomuto_branchless_cyclic`): every later use
            // of `p` became `(p - 16) + 16`, two instructions a trip and no
            // post-index fusion to pay for them.
            let steps: Option<Vec<(i64, bool)>> = if bump_cursor_on() {
                Some(self.bump_cursor_steps(p, h))
            } else {
                None
            };
            for i in self.func.layout.block_insts(h) {
                let InstructionData::Binary { opcode, args } = self.func.dfg.insts[i]
                else {
                    continue;
                };
                let is_sub = match opcode {
                    Opcode::Iadd => false,
                    Opcode::Isub => true,
                    _ => continue,
                };
                for side in 0..2 {
                    if is_sub && side == 1 {
                        break;
                    }
                    if self.func.dfg.resolve_aliases(args[side]) != p {
                        continue;
                    }
                    let k = self
                        .func
                        .dfg
                        .value_def(self.func.dfg.resolve_aliases(args[1 - side]))
                        .inst()
                        .and_then(|ci| match self.func.dfg.insts[ci] {
                            InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } => Some(imm.bits()),
                            _ => None,
                        });
                    let Some(k) = k else { break };
                    if steps.as_ref().is_some_and(|st| !st.contains(&(k, is_sub))) {
                        break;
                    }
                    if let Some((_, _, qk, qsub)) = kept {
                        if qk == k && qsub == is_sub {
                            dups.push(i);
                        } else {
                            // A second distinct step on the same base:
                            // it reads `p` too, so it stands between the
                            // memory op and `kept` in the liveness window
                            // only if placed later; leave it — remat
                            // below rewrites its operand like any other
                            // use, and dominance of `kept` is unaffected.
                        }
                    } else {
                        kept = Some((i, self.func.dfg.first_result(i), k, is_sub));
                    }
                    break;
                }
            }
            let Some((binst, qres, k, is_sub)) = kept else {
                continue;
            };
            if do_fold {
                for d in dups {
                    let dres = self.func.dfg.first_result(d);
                    self.func.layout.remove_inst(d);
                    self.func.dfg.detach_inst_results(d);
                    self.func.dfg.change_to_alias(dres, qres);
                    moved += 1;
                    aliased = true;
                }
            }
            // Uses of `p` that would keep it live: any inst in another
            // block, plus insts in `h` strictly after the kept bump.
            // (Uses between the memory op and the bump can't be remated
            // — `ploc` needs the bump result — but those make fusion
            // fail anyway.)
            let mut per_block: FxHashMap<Block, Vec<Inst>> = FxHashMap::default();
            let mut h_uses: Vec<Inst> = Vec::new();
            let mut seen_bump = false;
            let mut raw_set: FxHashSet<Value> = FxHashSet::default();
            let mut far_dups: Vec<Inst> = Vec::new();
            for i in self.func.layout.block_insts(h) {
                if i == binst {
                    seen_bump = true;
                    continue;
                }
                if !seen_bump {
                    continue;
                }
                for v in self.func.dfg.inst_values(i) {
                    if self.func.dfg.resolve_aliases(v) == p {
                        h_uses.push(i);
                        raw_set.insert(v);
                        break;
                    }
                }
            }
            for bb in self.func.layout.blocks() {
                if bb == h {
                    continue;
                }
                for i in self.func.layout.block_insts(bb) {
                    // PLIRON: the same bump again in a dominated block
                    // (the elaborator gives each using successor its
                    // own `iadd p,k`) is the kept result, not a use of
                    // `p` to remat as `(q - k) + k`.
                    if let InstructionData::Binary { opcode, args } = self.func.dfg.insts[i]
                        && opcode == (if is_sub { Opcode::Isub } else { Opcode::Iadd })
                    {
                        let side = (0..2usize).find(|&s| {
                            (s == 0 || !is_sub) && self.func.dfg.resolve_aliases(args[s]) == p
                        });
                        let same = side.is_some_and(|s| {
                            self.func
                                .dfg
                                .value_def(self.func.dfg.resolve_aliases(args[1 - s]))
                                .inst()
                                .is_some_and(|ci| {
                                    matches!(
                                        self.func.dfg.insts[ci],
                                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm }
                                            if imm.bits() == k
                                    )
                                })
                        });
                        if same {
                            far_dups.push(i);
                            continue;
                        }
                    }
                    for v in self.func.dfg.inst_values(i) {
                        if self.func.dfg.resolve_aliases(v) == p {
                            per_block.entry(bb).or_default().push(i);
                            raw_set.insert(v);
                            break;
                        }
                    }
                }
            }
            if do_fold {
                for d in far_dups {
                    let dres = self.func.dfg.first_result(d);
                    self.func.layout.remove_inst(d);
                    self.func.dfg.detach_inst_results(d);
                    self.func.dfg.change_to_alias(dres, qres);
                    moved += 1;
                    aliased = true;
                }
            }
            if !do_remat || (per_block.is_empty() && h_uses.is_empty()) {
                continue;
            }
            // PLIRON (`PLIRON_BUMPHOIST_ADD`, default on, `=0` off): fold
            // constant-offset `iadd(p, c)` / `isub(p, c)` uses directly onto
            // `qres` (`qres + (c - k)` / `qres + (c + k)`) before emitting
            // `bump_remat` (`qres - k`), so `sub x0, x13, #1; add x21, x0, #2`
            // becomes a single `add x21, x13, #1` and drops the remat
            // completely when no other use reads `p` itself.
            static FOLD_ADD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let fold_add = *FOLD_ADD.get_or_init(|| {
                std::env::var("PLIRON_BUMPHOIST_ADD").as_deref() != Ok("0")
            });
            let ty = self.func.dfg.value_type(qres);
            let rop = if is_sub { Opcode::Iadd } else { Opcode::Isub };
            if fold_add && ty.is_int() && ty.bits() <= 64 {
                let delta_p = if is_sub { k } else { k.wrapping_neg() };
                h_uses.retain(|&u| !self.bump_try_fold_add(u, &raw_set, qres, delta_p, ty, &mut aliased));
                for us in per_block.values_mut() {
                    us.retain(|&u| !self.bump_try_fold_add(u, &raw_set, qres, delta_p, ty, &mut aliased));
                }
                per_block.retain(|_, us| !us.is_empty());
                if per_block.is_empty() && h_uses.is_empty() {
                    continue;
                }
            }
            let h_loc = if h_uses.is_empty() {
                None
            } else {
                let nx = self.func.layout.next_inst(binst);
                Some(self.bump_remat(h, nx, qres, k, rop, ty))
            };
            for (&x, us) in per_block.iter() {
                let ploc = self.bump_remat(x, None, qres, k, rop, ty);
                for &u in us {
                    let dfg = &mut self.func.dfg;
                    dfg.insts[u].map_values(
                        &mut dfg.value_lists,
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                        |v| if raw_set.contains(&v) { ploc } else { v },
                    );
                }
                remats += 1;
            }
            if let Some(h_loc) = h_loc {
                for &u in h_uses.iter() {
                    let dfg = &mut self.func.dfg;
                    dfg.insts[u].map_values(
                        &mut dfg.value_lists,
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                        |v| if raw_set.contains(&v) { h_loc } else { v },
                    );
                }
                remats += 1;
            }
        }
        if aliased {
            // Lowering tracks per-value use counts and vregs by the
            // raw arg Value, so a detached alias would count on the
            // wrong slot; splice every use to the kept result now.
            self.func.dfg.resolve_all_aliases();
        }
        if moved > 0
            && *POSTIDX_DEBUG.get_or_init(|| std::env::var_os("PLIRON_POSTIDX_DEBUG").is_some())
        {
            eprintln!(
                "bumphoist {}: moved {} remat {}",
                self.func.name, moved, remats
            );
        }
    }

    /// PLIRON (`PLIRON_EXITPOST`, default on for an AArch64 build, `=0` off,
    /// `=1` on any target): a loop header parameter `p`
    /// whose every back edge passes `a = p + c` (`c` constant), read in a
    /// block outside the loop that `a`'s definition dominates, is read
    /// there as `a - c`. Without it `p` is live past `a`'s definition on
    /// the exit path, the two cannot share a register, and the back edge
    /// pays a copy plus the jump of its split edge (rayon's
    /// `partition_in_blocks` swap loop: `b.ls exit; mov x5, x7; b top`
    /// where LLVM, rewriting exit values in terms of the incremented one,
    /// has one `b.ne`). Runs after the egraph, which would fold
    /// `(p + c) - c` back to `p`.
    fn exit_post(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{Block, Inst, InstBuilder, InstructionData, Opcode, Value};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_aarch64_knob(&ON, "PLIRON_EXITPOST") {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        // Uses are matched by raw value below.
        self.func.dfg.resolve_all_aliases();
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();

        // `p -> (a, c, loop, block of a)`.
        let mut cand: FxHashMap<Value, (Value, i64, crate::loop_analysis::Loop, Block)> =
            FxHashMap::default();
        for lp in self.loop_analysis.loops() {
            let h = self.loop_analysis.loop_header(lp);
            let np = self.func.dfg.num_block_params(h);
            if np == 0 {
                continue;
            }
            let mut next: Vec<Option<Value>> = vec![None; np];
            let mut ok: Vec<bool> = vec![true; np];
            let mut any = false;
            for pred in self.cfg.pred_iter(h) {
                if !self.loop_analysis.is_in_loop(pred.block, lp) {
                    continue;
                }
                any = true;
                let dfg = &self.func.dfg;
                for d in dfg.insts[pred.inst].branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
                    if d.block(&dfg.value_lists) != h {
                        continue;
                    }
                    let args: Vec<_> = d.args(&dfg.value_lists).collect();
                    for k in 0..np {
                        let v = args.get(k).and_then(|a| a.as_value()).map(|v| dfg.resolve_aliases(v));
                        match (v, next[k]) {
                            (None, _) => ok[k] = false,
                            (Some(v), None) => next[k] = Some(v),
                            (Some(v), Some(w)) if v != w => ok[k] = false,
                            _ => {}
                        }
                    }
                }
            }
            if !any {
                continue;
            }
            for k in 0..np {
                let (true, Some(a)) = (ok[k], next[k]) else { continue };
                let p = self.func.dfg.block_params(h)[k];
                let pty = self.func.dfg.value_type(p);
                if pty != crate::ir::types::I32 && pty != crate::ir::types::I64 {
                    continue;
                }
                let Some(ai) = self.func.dfg.value_def(a).inst() else { continue };
                let InstructionData::Binary { opcode, args } = self.func.dfg.insts[ai] else {
                    continue;
                };
                let konst = |v: Value| -> Option<i64> {
                    let v = self.func.dfg.resolve_aliases(v);
                    match self.func.dfg.insts[self.func.dfg.value_def(v).inst()?] {
                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                        _ => None,
                    }
                };
                let r = |v: Value| self.func.dfg.resolve_aliases(v);
                let c = match opcode {
                    Opcode::Iadd if r(args[0]) == p => konst(args[1]),
                    Opcode::Iadd if r(args[1]) == p => konst(args[0]),
                    Opcode::Isub if r(args[0]) == p => konst(args[1]).map(|c| c.wrapping_neg()),
                    _ => None,
                };
                let (Some(c), Some(ab)) = (c, self.func.layout.inst_block(ai)) else { continue };
                if c == 0 || !self.loop_analysis.is_in_loop(ab, lp) {
                    continue;
                }
                cand.insert(p, (a, c, lp, ab));
            }
        }
        if cand.is_empty() {
            return;
        }
        // One walk: the uses each rewrite takes, grouped by block.
        let mut uses: FxHashMap<(Value, Block), Vec<Inst>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            if !self.domtree.is_reachable(b) {
                continue;
            }
            // A block that is only its terminator is a forwarder the branch
            // folding removes; an `iadd` in it would keep the block and
            // cost a jump on the way out (httparse +0.66% before this).
            if self.func.layout.first_inst(b) == self.func.layout.last_inst(b) {
                continue;
            }
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    let Some(&(_, _, lp, ab)) = cand.get(&v) else { continue };
                    if self.loop_analysis.is_in_loop(b, lp) || !self.domtree.block_dominates(ab, b) {
                        continue;
                    }
                    let e = uses.entry((v, b)).or_default();
                    if e.last() != Some(&i) {
                        e.push(i);
                    }
                }
            }
        }
        if uses.is_empty() {
            return;
        }
        let mut keys: Vec<(Value, Block)> = uses.keys().copied().collect();
        keys.sort();
        let mut n = 0usize;
        for (p, b) in keys {
            let (a, c, _, _) = cand[&p];
            let ty = self.func.dfg.value_type(p);
            let Some(first) = self.func.layout.first_inst(b) else { continue };
            let mut cur = FuncCursor::new(&mut self.func).at_inst(first);
            let mask = if ty.bits() == 64 { u64::MAX } else { (1u64 << ty.bits()) - 1 };
            let k = cur.ins().iconst(ty, (c.wrapping_neg() as u64 & mask) as i64);
            let t = cur.ins().iadd(a, k);
            for &u in &uses[&(p, b)] {
                let dfg = &mut self.func.dfg;
                dfg.insts[u].map_values(
                    &mut dfg.value_lists,
                    &mut dfg.jump_tables,
                    &mut dfg.exception_tables,
                    |v| if v == p { t } else { v },
                );
            }
            n += 1;
        }
        if n > 0 && std::env::var_os("PLIRON_EXITPOST_DEBUG").is_some() {
            eprintln!("exitpost {}: {} exit reads", self.func.name, n);
        }
    }

    /// PLIRON (`PLIRON_EXIT_OFFPARAM`, default on since 2026-12-26, `=0` off):
    /// at a loop-exit merge block `b`, if block parameter `j` equals parameter
    /// `i` plus the same constant `k` (mod 2^w) on every incoming edge, and on
    /// at least one deeper-loop predecessor `arg_j` is an in-loop `iadd`/`isub`
    /// whose only uses are on these dropped exit edges, drop parameter `j` and
    /// materialize `p_j = p_i + k` once at entry to `b`.
    /// Eliminates dead-in-loop midpoint address calculations left behind by
    /// 2x-unrolled loops (e.g. `quicksort`'s `v_mid = cur + 16` alongside
    /// `v_next = cur + 32`, where the pre-loop edge passes `base + 16` and
    /// `base + 32`). Runs after `egraph` so the egraph cannot fold it back.
    fn exit_offparam(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Value};
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_EXIT_OFFPARAM").as_deref() != Ok("0")) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.func.dfg.resolve_all_aliases();
        self.compute_cfg();
        self.compute_loop_analysis();

        let entry = self.func.layout.entry_block();
        let mut incoming: FxHashMap<Block, Vec<(Block, Inst, usize)>> = FxHashMap::default();
        let mut total_uses: FxHashMap<Value, u32> = FxHashMap::default();

        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(inst) {
                    *total_uses.entry(self.func.dfg.resolve_aliases(v)).or_insert(0) += 1;
                }
            }
            let Some(t) = self.func.layout.last_inst(b) else { continue };
            let f = &self.func;
            for (k, bc) in f.dfg.insts[t]
                .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                let tb = bc.block(&f.dfg.value_lists);
                let np = f.dfg.num_block_params(tb);
                if (2..=16).contains(&np) {
                    incoming.entry(tb).or_default().push((b, t, k));
                }
            }
        }

        let peel_off = |func: &crate::ir::Function, mut v: Value| -> (Value, u64) {
            let mut off: u64 = 0;
            for _ in 0..2 {
                v = func.dfg.resolve_aliases(v);
                let Some(di) = func.dfg.value_def(v).inst() else { break };
                let InstructionData::Binary { opcode, args } = func.dfg.insts[di] else { break };
                let konst = |x: Value| -> Option<u64> {
                    let x = func.dfg.resolve_aliases(x);
                    match func.dfg.insts[func.dfg.value_def(x).inst()?] {
                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
                            Some(imm.bits() as u64)
                        }
                        _ => None,
                    }
                };
                match opcode {
                    Opcode::Iadd => {
                        if let Some(c) = konst(args[1]) {
                            off = off.wrapping_add(c);
                            v = args[0];
                        } else if let Some(c) = konst(args[0]) {
                            off = off.wrapping_add(c);
                            v = args[1];
                        } else {
                            break;
                        }
                    }
                    Opcode::Isub => {
                        if let Some(c) = konst(args[1]) {
                            off = off.wrapping_sub(c);
                            v = args[0];
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            (func.dfg.resolve_aliases(v), off)
        };

        let const_diff = |func: &crate::ir::Function, a: Value, b: Value, mask: u64| -> Option<u64> {
            let (ba, oa) = peel_off(func, a);
            let (bb, ob) = peel_off(func, b);
            if ba == bb {
                return Some(ob.wrapping_sub(oa) & mask);
            }
            let konst = |x: Value| -> Option<u64> {
                match func.dfg.insts[func.dfg.value_def(x).inst()?] {
                    InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
                        Some(imm.bits() as u64)
                    }
                    _ => None,
                }
            };
            if let (Some(ca), Some(cb)) = (konst(ba), konst(bb)) {
                return Some(cb.wrapping_add(ob).wrapping_sub(ca.wrapping_add(oa)) & mask);
            }
            None
        };

        let is_in_loop_pure_addsub = |func: &crate::ir::Function,
                                      la: &crate::loop_analysis::LoopAnalysis,
                                      v: Value,
                                      target_lvl: usize|
         -> Option<Inst> {
            let di = func.dfg.value_def(v).inst()?;
            let db = func.layout.inst_block(di)?;
            if la.loop_level(db).level() <= target_lvl {
                return None;
            }
            match func.dfg.insts[di] {
                InstructionData::Binary { opcode: Opcode::Iadd | Opcode::Isub, .. } => Some(di),
                _ => None,
            }
        };

        let mut blocks: Vec<Block> = incoming.keys().copied().collect();
        blocks.sort_unstable();
        let mut any_changed = false;

        for b in blocks {
            if Some(b) == entry {
                continue;
            }
            let (Some(first), Some(last)) = (self.func.layout.first_inst(b), self.func.layout.last_inst(b)) else {
                continue;
            };
            if first == last {
                continue;
            }
            let target_lvl = self.loop_analysis.loop_level(b).level();
            let edges = &incoming[&b];
            if !edges.iter().any(|&(pb, _, _)| self.loop_analysis.loop_level(pb).level() > target_lvl) {
                continue;
            }
            let params: Vec<Value> = self.func.dfg.block_params(b).to_vec();
            let args: Vec<Vec<Option<Value>>> = edges
                .iter()
                .map(|&(_, t, k)| {
                    let f = &self.func;
                    let bc = f.dfg.insts[t]
                        .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[k];
                    bc.args(&f.dfg.value_lists)
                        .map(|a| match a {
                            BlockArg::Value(v) => Some(f.dfg.resolve_aliases(v)),
                            _ => None,
                        })
                        .collect()
                })
                .collect();
            if args.iter().any(|a| a.len() != params.len()) {
                continue;
            }

            let mut dead = vec![false; params.len()];
            let mut plan: Vec<(usize, usize, u64, Vec<Inst>)> = Vec::new();

            let kills_loop_insts = |drop_idx: usize| -> Vec<Inst> {
                let mut drop_uses: FxHashMap<Value, u32> = FxHashMap::default();
                for a in &args {
                    if let Some(v) = a[drop_idx] {
                        *drop_uses.entry(v).or_insert(0) += 1;
                    }
                }
                let mut dead_insts: Vec<Inst> = Vec::new();
                for (ei, &(pb, _, _)) in edges.iter().enumerate() {
                    if self.loop_analysis.loop_level(pb).level() <= target_lvl {
                        continue;
                    }
                    let Some(v) = args[ei][drop_idx] else { continue };
                    if total_uses.get(&v).copied().unwrap_or(0) != drop_uses.get(&v).copied().unwrap_or(0) {
                        continue;
                    }
                    if let Some(di) = is_in_loop_pure_addsub(&self.func, &self.loop_analysis, v, target_lvl) {
                        if !dead_insts.contains(&di) {
                            dead_insts.push(di);
                        }
                    }
                }
                dead_insts
            };

            for i in 0..params.len() {
                if dead[i] {
                    continue;
                }
                let ty = self.func.dfg.value_type(params[i]);
                if ty != crate::ir::types::I32 && ty != crate::ir::types::I64 {
                    continue;
                }
                let mask = if ty.bits() == 64 { u64::MAX } else { (1u64 << ty.bits()) - 1 };
                for j in i + 1..params.len() {
                    if dead[i] || dead[j] || self.func.dfg.value_type(params[j]) != ty {
                        continue;
                    }
                    let mut diff: Option<u64> = None;
                    let mut ok = true;
                    for a in &args {
                        let (Some(va), Some(vb)) = (a[i], a[j]) else {
                            ok = false;
                            break;
                        };
                        let Some(d) = const_diff(&self.func, va, vb, mask) else {
                            ok = false;
                            break;
                        };
                        match diff {
                            None => diff = Some(d),
                            Some(prev) if prev != d => {
                                ok = false;
                                break;
                            }
                            _ => {}
                        }
                    }
                    let Some(k) = (if ok { diff } else { None }) else { continue };
                    if k == 0 {
                        continue;
                    }
                    let kills_j = kills_loop_insts(j);
                    if !kills_j.is_empty() {
                        dead[j] = true;
                        plan.push((i, j, k, kills_j));
                        continue;
                    }
                    let kills_i = kills_loop_insts(i);
                    if !kills_i.is_empty() {
                        dead[i] = true;
                        let neg_k = k.wrapping_neg() & mask;
                        plan.push((j, i, neg_k, kills_i));
                        break;
                    }
                }
            }

            if plan.is_empty() {
                continue;
            }
            any_changed = true;

            // Materialize each dropped param as `p_keep + k` at entry to `b`.
            let mut repl: Vec<(Value, Value)> = Vec::with_capacity(plan.len());
            let mut to_remove_insts: Vec<Inst> = Vec::new();
            for &(keep_idx, drop_idx, k, ref dead_insts) in &plan {
                let p_keep = params[keep_idx];
                let p_drop = params[drop_idx];
                let ty = self.func.dfg.value_type(p_keep);
                let mut cur = FuncCursor::new(&mut self.func).at_inst(first);
                let kc = cur.ins().iconst(ty, k as i64);
                let v_new = cur.ins().iadd(p_keep, kc);
                repl.push((p_drop, v_new));
                for &di in dead_insts {
                    if !to_remove_insts.contains(&di) {
                        to_remove_insts.push(di);
                    }
                }
            }

            // Drop dead argument positions from every incoming edge.
            for &(_, t, k) in edges {
                let dfg = &mut self.func.dfg;
                let old: Vec<BlockArg> = {
                    let d = dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables);
                    d[k].args(&dfg.value_lists).collect()
                };
                let kept: Vec<BlockArg> = old
                    .into_iter()
                    .enumerate()
                    .filter(|(n, _)| !dead[*n])
                    .map(|(_, a)| a)
                    .collect();
                let nb = BlockCall::new(b, kept.into_iter(), &mut dfg.value_lists);
                let d = dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                d[k] = nb;
            }

            // Remove dropped block params and alias them to their entry materializations.
            for &(p_drop, v_new) in repl.iter().rev() {
                self.func.dfg.remove_block_param(p_drop);
                self.func.dfg.change_to_alias(p_drop, v_new);
            }

            // Remove the now-unused in-loop iadd/isub instructions.
            for di in to_remove_insts {
                if self.func.layout.inst_block(di).is_some() {
                    self.func.layout.remove_inst(di);
                }
            }
        }

        if any_changed {
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_DERIVED_LOOPPARAM`, default on, `=0` off): at a loop header `h`,
    /// if block parameter `j` equals `base + (param_i << shift)` (`shift` in
    /// `0..=4`, `base` loop-invariant) on every incoming edge — including an
    /// entry edge passing `arg_i = 0, arg_j = base` — and `p_j` is only used
    /// inside `h` as a load/store address while at least one backedge computes
    /// `arg_j` inside the loop solely for that backedge, drop parameter `j`
    /// and materialize `base + (p_i << shift)` right before `p_j`'s first use
    /// in `h`.
    /// Eliminates redundant loop-carried scaled pointers in loops with
    /// non-constant index updates (e.g. Rust `quicksort`'s branchless
    /// partition `gap = base + (num_lt << 4)` where `num_lt += is_lt`), letting
    /// x86-64 fold `base + shifted` into SIB addressing and overwrite dead
    /// `p_i` in place with `shl`.
    fn derived_loopparam(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{
            types, Block, BlockArg, BlockCall, Inst, InstBuilder, InstructionData, Opcode, Value,
            ValueDef,
        };
        use crate::FxHashMap;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| {
            std::env::var("PLIRON_DERIVED_LOOPPARAM").as_deref() != Ok("0")
        }) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.func.dfg.resolve_all_aliases();
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();

        let entry = self.func.layout.entry_block();
        let mut incoming: FxHashMap<Block, Vec<(Block, Inst, usize)>> = FxHashMap::default();
        let mut total_uses: FxHashMap<Value, u32> = FxHashMap::default();
        // Per value: (first_use_block_and_inst_in_same_block, all_uses_in_one_block, all_addr_uses)
        let mut use_blk: FxHashMap<Value, Option<Block>> = FxHashMap::default();
        let mut first_use: FxHashMap<Value, Inst> = FxHashMap::default();
        let mut non_addr_use: crate::FxHashSet<Value> = crate::FxHashSet::default();
        let mut passed_on_edge: crate::FxHashSet<Value> = crate::FxHashSet::default();

        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                let f = &self.func;
                let addr_arg = match f.dfg.insts[inst] {
                    InstructionData::Load { arg, .. } => Some(f.dfg.resolve_aliases(arg)),
                    InstructionData::Store { args: [val, addr], .. } => {
                        let (val, addr) = (f.dfg.resolve_aliases(val), f.dfg.resolve_aliases(addr));
                        (val != addr).then_some(addr)
                    }
                    _ => None,
                };
                for &v in f.dfg.inst_args(inst) {
                    let v = f.dfg.resolve_aliases(v);
                    *total_uses.entry(v).or_insert(0) += 1;
                    first_use.entry(v).or_insert(inst);
                    let e = use_blk.entry(v).or_insert(Some(b));
                    if *e != Some(b) {
                        *e = None;
                    }
                    if addr_arg != Some(v) {
                        non_addr_use.insert(v);
                    }
                }
                for (k, bc) in f.dfg.insts[inst]
                    .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    for a in bc.args(&f.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = f.dfg.resolve_aliases(v);
                            *total_uses.entry(v).or_insert(0) += 1;
                            passed_on_edge.insert(v);
                        }
                    }
                    let tb = bc.block(&f.dfg.value_lists);
                    let np = f.dfg.num_block_params(tb);
                    if (2..=16).contains(&np) {
                        incoming.entry(tb).or_default().push((b, inst, k));
                    }
                }
            }
        }

        let iconst_of = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let v = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };

        // Match `v == base + (idx << shift)` (with `shift` in 0..=4), returning
        // `(base, shift, add_inst, optional_shift_inst)`.
        let match_scaled_add = |f: &crate::ir::Function,
                                v: Value,
                                idx: Value|
         -> Option<(Value, u8, Inst, Option<Inst>)> {
            let di = f.dfg.value_def(v).inst()?;
            let InstructionData::Binary { opcode: Opcode::Iadd, args } = f.dfg.insts[di] else {
                return None;
            };
            let (a, b) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
            for (term, other) in [(a, b), (b, a)] {
                if term == idx {
                    return Some((other, 0, di, None));
                }
                if let Some(si) = f.dfg.value_def(term).inst() {
                    if let InstructionData::Binary { opcode, args: sargs } = f.dfg.insts[si] {
                        let (sx, sy) = (f.dfg.resolve_aliases(sargs[0]), f.dfg.resolve_aliases(sargs[1]));
                        match opcode {
                            Opcode::Ishl if sx == idx => {
                                if let Some(sh) = iconst_of(f, sy).filter(|&k| (1..=4).contains(&k)) {
                                    return Some((other, sh as u8, di, Some(si)));
                                }
                            }
                            Opcode::Imul if sx == idx => {
                                if let Some(m) = iconst_of(f, sy) {
                                    if matches!(m, 2 | 4 | 8 | 16) {
                                        return Some((other, m.trailing_zeros() as u8, di, Some(si)));
                                    }
                                }
                            }
                            Opcode::Imul if sy == idx => {
                                if let Some(m) = iconst_of(f, sx) {
                                    if matches!(m, 2 | 4 | 8 | 16) {
                                        return Some((other, m.trailing_zeros() as u8, di, Some(si)));
                                    }
                                }
                            }
                            Opcode::Iadd if sx == idx && sy == idx => {
                                return Some((other, 1, di, Some(si)));
                            }
                            _ => {}
                        }
                    }
                }
            }
            None
        };

        // Verify that `v == base + (idx << shift)` (mod 2^w) on an incoming edge.
        let edge_matches = |f: &crate::ir::Function,
                            v: Value,
                            idx: Value,
                            base: Value,
                            shift: u8,
                            mask: u64|
         -> bool {
            if let Some(c) = iconst_of(f, idx) {
                let off = ((c as u64).wrapping_shl(shift as u32)) & mask;
                if off == 0 {
                    return v == base;
                }
                if let Some(di) = f.dfg.value_def(v).inst() {
                    if let InstructionData::Binary { opcode: Opcode::Iadd, args } = f.dfg.insts[di] {
                        let (a, b) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
                        if a == base && iconst_of(f, b).is_some_and(|k| (k as u64 & mask) == off) {
                            return true;
                        }
                        if b == base && iconst_of(f, a).is_some_and(|k| (k as u64 & mask) == off) {
                            return true;
                        }
                    }
                }
                return false;
            }
            match_scaled_add(f, v, idx).is_some_and(|(eb, esh, _, _)| eb == base && esh == shift)
        };

        let mut headers: Vec<Block> = incoming.keys().copied().collect();
        headers.sort_unstable();
        let mut any_changed = false;

        for h in headers {
            if Some(h) == entry || !self.domtree.is_reachable(h) {
                continue;
            }
            let Some(lp) = self.loop_analysis.is_loop_header(h) else {
                continue;
            };
            let edges = &incoming[&h];
            let has_back = edges.iter().any(|&(pb, _, _)| self.loop_analysis.is_in_loop(pb, lp));
            let has_entry = edges.iter().any(|&(pb, _, _)| !self.loop_analysis.is_in_loop(pb, lp));
            if !has_back || !has_entry {
                continue;
            }
            let params: Vec<Value> = self.func.dfg.block_params(h).to_vec();
            let args: Vec<Vec<Option<Value>>> = edges
                .iter()
                .map(|&(_, t, k)| {
                    let f = &self.func;
                    let bc = f.dfg.insts[t]
                        .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[k];
                    bc.args(&f.dfg.value_lists)
                        .map(|a| match a {
                            BlockArg::Value(v) => Some(f.dfg.resolve_aliases(v)),
                            _ => None,
                        })
                        .collect()
                })
                .collect();
            if args.iter().any(|a| a.len() != params.len()) {
                continue;
            }

            let mut dead = vec![false; params.len()];
            let mut pinned = vec![false; params.len()];
            let mut plan: Vec<(usize, usize, Value, u8, Inst, Vec<Inst>)> = Vec::new();

            for j in 0..params.len() {
                if dead[j] || pinned[j] {
                    continue;
                }
                let pj = params[j];
                let ty = self.func.dfg.value_type(pj);
                if ty != types::I64 && ty != types::I32 {
                    continue;
                }
                // `p_j` must be used only inside `h`, only as load/store addresses,
                // and never passed on any branch/exit edge.
                if passed_on_edge.contains(&pj)
                    || non_addr_use.contains(&pj)
                    || use_blk.get(&pj) != Some(&Some(h))
                {
                    continue;
                }
                let Some(&insert_at) = first_use.get(&pj) else { continue };
                let mask = if ty == types::I64 { u64::MAX } else { u32::MAX as u64 };

                // Count dropped edge uses of each value passed at param slot `j`.
                let mut drop_uses: FxHashMap<Value, u32> = FxHashMap::default();
                for a in &args {
                    if let Some(v) = a[j] {
                        *drop_uses.entry(v).or_insert(0) += 1;
                    }
                }

                for i in 0..params.len() {
                    if i == j || dead[i] || self.func.dfg.value_type(params[i]) != ty {
                        continue;
                    }
                    // Infer `(base, shift)` from a backedge where `arg_j` is a dead-if-dropped
                    // in-loop `base + (arg_i << shift)`.
                    let mut inferred: Option<(Value, u8)> = None;
                    for (ei, &(pb, _, _)) in edges.iter().enumerate() {
                        if !self.loop_analysis.is_in_loop(pb, lp) {
                            continue;
                        }
                        let (Some(vi), Some(vj)) = (args[ei][i], args[ei][j]) else { continue };
                        if total_uses.get(&vj).copied().unwrap_or(0)
                            != drop_uses.get(&vj).copied().unwrap_or(0)
                        {
                            continue;
                        }
                        if let Some((base, shift, di, _)) = match_scaled_add(&self.func, vj, vi) {
                            let Some(db) = self.func.layout.inst_block(di) else { continue };
                            if !self.loop_analysis.is_in_loop(db, lp) {
                                continue;
                            }
                            let base_blk = match self.func.dfg.value_def(base) {
                                ValueDef::Result(bi, _) => self.func.layout.inst_block(bi),
                                ValueDef::Param(bb, _) => Some(bb),
                                _ => None,
                            };
                            if let Some(bb) = base_blk
                                && bb != h
                                && !self.loop_analysis.is_in_loop(bb, lp)
                                && self.domtree.block_dominates(bb, h)
                            {
                                inferred = Some((base, shift));
                                break;
                            }
                        }
                    }
                    let Some((base, shift)) = inferred else { continue };

                    // Verify EVERY incoming edge (entry + backedges) satisfies `arg_j == base + (arg_i << shift)`.
                    let mut all_ok = true;
                    let mut dead_insts: Vec<Inst> = Vec::new();
                    for (ei, &(pb, _, _)) in edges.iter().enumerate() {
                        let (Some(vi), Some(vj)) = (args[ei][i], args[ei][j]) else {
                            all_ok = false;
                            break;
                        };
                        if !edge_matches(&self.func, vj, vi, base, shift, mask) {
                            all_ok = false;
                            break;
                        }
                        if self.loop_analysis.is_in_loop(pb, lp)
                            && total_uses.get(&vj).copied().unwrap_or(0)
                                == drop_uses.get(&vj).copied().unwrap_or(0)
                        {
                            if let Some((_, _, di, opt_si)) = match_scaled_add(&self.func, vj, vi) {
                                if !dead_insts.contains(&di) {
                                    dead_insts.push(di);
                                }
                                if let Some(si) = opt_si {
                                    let sv = self.func.dfg.first_result(si);
                                    if total_uses.get(&sv).copied().unwrap_or(0) == 1
                                        && !dead_insts.contains(&si)
                                    {
                                        dead_insts.push(si);
                                    }
                                }
                            }
                        }
                    }
                    if all_ok && !dead_insts.is_empty() {
                        dead[j] = true;
                        pinned[i] = true;
                        plan.push((i, j, base, shift, insert_at, dead_insts));
                        break;
                    }
                }
            }

            if plan.is_empty() {
                continue;
            }
            any_changed = true;

            let mut repl: Vec<(Value, Value)> = Vec::with_capacity(plan.len());
            let mut to_remove_insts: Vec<Inst> = Vec::new();
            for &(idx_pos, drop_pos, base, shift, insert_at, ref dead_insts) in &plan {
                let p_idx = params[idx_pos];
                let p_drop = params[drop_pos];
                let ty = self.func.dfg.value_type(p_idx);
                let mut cur = FuncCursor::new(&mut self.func).at_inst(insert_at);
                let scaled = if shift == 0 {
                    p_idx
                } else {
                    let shc = cur.ins().iconst(ty, shift as i64);
                    cur.ins().ishl(p_idx, shc)
                };
                let v_new = cur.ins().iadd(base, scaled);
                repl.push((p_drop, v_new));
                for &di in dead_insts {
                    if !to_remove_insts.contains(&di) {
                        to_remove_insts.push(di);
                    }
                }
            }

            for &(_, t, k) in edges {
                let dfg = &mut self.func.dfg;
                let old: Vec<BlockArg> = {
                    let d = dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables);
                    d[k].args(&dfg.value_lists).collect()
                };
                let kept: Vec<BlockArg> = old
                    .into_iter()
                    .enumerate()
                    .filter(|(n, _)| !dead[*n])
                    .map(|(_, a)| a)
                    .collect();
                let nb = BlockCall::new(h, kept.into_iter(), &mut dfg.value_lists);
                let d = dfg.insts[t]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                d[k] = nb;
            }

            for &(p_drop, v_new) in repl.iter().rev() {
                self.func.dfg.remove_block_param(p_drop);
                self.func.dfg.change_to_alias(p_drop, v_new);
            }

            for di in to_remove_insts {
                if self.func.layout.inst_block(di).is_some() {
                    self.func.layout.remove_inst(di);
                }
            }
        }

        if any_changed {
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_X64_SELADD_IMM`, default on, `=0` off, x86-64 only): rewrite
    /// `iadd(p, select(cond, k, 0))` (single-use `select`, `k` a nonzero
    /// `simm32` constant, either arm order) into `select(cond, iadd(p, k), p)`.
    /// Avoids materializing `0` + loading `k` from a RIP-relative constant pool
    /// for `cmov` (`mov $0, r; cmov [rip+const], r; add r, p`), lowering instead
    /// to `lea k(p), tmp; cmov tmp, p` (2 register-only instructions, 0 loads;
    /// and unlocks `PLIRON_X64_SELCARRY` when `k == 1`).
    fn x64_seladd_imm(&mut self, isa: &dyn TargetIsa) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{types, Inst, InstBuilder, InstructionData, Opcode, Value};
        use crate::FxHashMap;

        if !matches!(isa.triple().architecture, target_lexicon::Architecture::X86_64) {
            return;
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| {
            std::env::var("PLIRON_X64_SELADD_IMM").as_deref() != Ok("0")
        }) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.func.dfg.resolve_all_aliases();

        let mut uses: FxHashMap<Value, u32> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(inst) {
                    *uses.entry(self.func.dfg.resolve_aliases(v)).or_insert(0) += 1;
                }
            }
        }

        let iconst_of = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let v = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };

        let mut work: Vec<(Inst, Inst, Value, Value, i64, bool)> = Vec::new();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                let InstructionData::Binary { opcode: Opcode::Iadd, args } = self.func.dfg.insts[inst]
                else {
                    continue;
                };
                let res = self.func.dfg.first_result(inst);
                let ty = self.func.dfg.value_type(res);
                if ty != types::I64 && ty != types::I32 {
                    continue;
                }
                let (a0, a1) = (
                    self.func.dfg.resolve_aliases(args[0]),
                    self.func.dfg.resolve_aliases(args[1]),
                );
                for (p, s) in [(a0, a1), (a1, a0)] {
                    if uses.get(&s).copied().unwrap_or(0) != 1 {
                        continue;
                    }
                    let Some(si) = self.func.dfg.value_def(s).inst() else { continue };
                    if self.func.layout.inst_block(si) != Some(b) {
                        continue;
                    }
                    let InstructionData::Ternary { opcode: Opcode::Select, args: sargs } =
                        self.func.dfg.insts[si]
                    else {
                        continue;
                    };
                    let cond = self.func.dfg.resolve_aliases(sargs[0]);
                    let (ct, cf) = (iconst_of(&self.func, sargs[1]), iconst_of(&self.func, sargs[2]));
                    let (k, true_is_k) = match (ct, cf) {
                        (Some(k), Some(0)) if k != 0 && i32::try_from(k).is_ok() => (k, true),
                        (Some(0), Some(k)) if k != 0 && i32::try_from(k).is_ok() => (k, false),
                        _ => continue,
                    };
                    work.push((inst, si, p, cond, k, true_is_k));
                    break;
                }
            }
        }

        if work.is_empty() {
            return;
        }
        for (add_i, sel_i, p, cond, k, true_is_k) in work {
            let p = self.func.dfg.resolve_aliases(p);
            let cond = self.func.dfg.resolve_aliases(cond);
            let old_res = self.func.dfg.first_result(add_i);
            let ty = self.func.dfg.value_type(old_res);
            let mut cur = FuncCursor::new(&mut self.func).at_inst(add_i);
            let kc = cur.ins().iconst(ty, k);
            let bumped = cur.ins().iadd(p, kc);
            let new_res = if true_is_k {
                cur.ins().select(cond, bumped, p)
            } else {
                cur.ins().select(cond, p, bumped)
            };
            self.func.layout.remove_inst(add_i);
            self.func.dfg.detach_inst_results(add_i);
            self.func.dfg.change_to_alias(old_res, new_res);
            if self.func.layout.inst_block(sel_i).is_some() {
                self.func.layout.remove_inst(sel_i);
            }
        }
        self.func.dfg.resolve_all_aliases();
    }

    /// PLIRON (`PLIRON_BOOL_NE_XOR`, default on, `=0` off): rewrite `icmp.i8 ne a, b`
    /// into `bxor.i8 a, b` when both `a` and `b` are provably `{0, 1}`
    /// (non-constant) booleans (from `icmp`/`fcmp`/`band(_, 1)`) and the
    /// result is materialized as a value rather than consumed exclusively by
    /// `brif`/`select`. Turns `cmp %dil, %al; setne %al` (2 insns, or `cmp;
    /// cset` on aarch64) into `xor %dil, %al` (1 insn).
    fn bool_ne_xor(&mut self) {
        use crate::ir::condcodes::IntCC;
        use crate::ir::{types, Inst, InstructionData, Opcode, Value};
        use crate::FxHashSet;

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| {
            std::env::var("PLIRON_BOOL_NE_XOR").as_deref() != Ok("0")
        }) {
            return;
        }
        if self.func.layout.num_blocks() == 0 {
            return;
        }
        self.func.dfg.resolve_all_aliases();

        let iconst_of = |f: &crate::ir::Function, v: Value| -> Option<i64> {
            let v = f.dfg.resolve_aliases(v);
            let di = f.dfg.value_def(v).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };

        let is_bool01 = |f: &crate::ir::Function, v: Value| -> bool {
            let v = f.dfg.resolve_aliases(v);
            let Some(di) = f.dfg.value_def(v).inst() else { return false };
            match f.dfg.insts[di] {
                InstructionData::IntCompare { .. } | InstructionData::FloatCompare { .. } => true,
                InstructionData::Binary { opcode: Opcode::Band, args } => {
                    iconst_of(f, args[0]) == Some(1) || iconst_of(f, args[1]) == Some(1)
                }
                _ => false,
            }
        };

        // Values that have at least one non-(brif/select-cond) use.
        let mut materialized: FxHashSet<Value> = FxHashSet::default();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                let data = &self.func.dfg.insts[inst];
                let op = data.opcode();
                let is_cond_only_user = matches!(op, Opcode::Brif | Opcode::Select);
                for (pos, v) in self.func.dfg.inst_values(inst).enumerate() {
                    if is_cond_only_user && pos == 0 {
                        continue;
                    }
                    materialized.insert(self.func.dfg.resolve_aliases(v));
                }
            }
        }

        let mut work: Vec<(Inst, Value, Value)> = Vec::new();
        for b in self.func.layout.blocks() {
            for inst in self.func.layout.block_insts(b) {
                let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: IntCC::NotEqual,
                    args: [a, b_arg],
                } = self.func.dfg.insts[inst]
                else {
                    continue;
                };
                let (a, b_arg) = (
                    self.func.dfg.resolve_aliases(a),
                    self.func.dfg.resolve_aliases(b_arg),
                );
                if self.func.dfg.value_type(a) != types::I8
                    || self.func.dfg.value_type(b_arg) != types::I8
                {
                    continue;
                }
                let res = self.func.dfg.first_result(inst);
                if !materialized.contains(&res) {
                    continue;
                }
                if is_bool01(&self.func, a) && is_bool01(&self.func, b_arg) {
                    work.push((inst, a, b_arg));
                }
            }
        }

        for (inst, a, b_arg) in work {
            self.func.dfg.insts[inst] = InstructionData::Binary {
                opcode: Opcode::Bxor,
                args: [a, b_arg],
            };
        }
    }

    /// PLIRON (`PLIRON_BUMPHOIST_CURSOR`): the constant steps `(k, is_sub)`
    /// of `p` that the edges into `h` pass as some parameter of `h`
    /// (`iadd p, k` or `isub p, k`).
    fn bump_cursor_steps(&self, p: crate::ir::Value, h: crate::ir::Block) -> Vec<(i64, bool)> {
        use crate::ir::{InstructionData, Opcode};
        let mut out: Vec<(i64, bool)> = Vec::new();
        for pr in self.cfg.pred_iter(h) {
            let dfg = &self.func.dfg;
            for bc in dfg.insts[pr.inst].branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
                if bc.block(&dfg.value_lists) != h {
                    continue;
                }
                for a in bc.args(&dfg.value_lists) {
                    let Some(v) = a.as_value() else { continue };
                    let v = dfg.resolve_aliases(v);
                    let Some(di) = dfg.value_def(v).inst() else { continue };
                    let InstructionData::Binary { opcode, args } = dfg.insts[di] else { continue };
                    let is_sub = match opcode {
                        Opcode::Iadd => false,
                        Opcode::Isub => true,
                        _ => continue,
                    };
                    for side in 0..2usize {
                        if is_sub && side == 1 {
                            break;
                        }
                        if dfg.resolve_aliases(args[side]) != p {
                            continue;
                        }
                        if let Some(ci) = dfg.value_def(dfg.resolve_aliases(args[1 - side])).inst()
                            && let InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } = dfg.insts[ci]
                            && !out.contains(&(imm.bits(), is_sub))
                        {
                            out.push((imm.bits(), is_sub));
                        }
                        break;
                    }
                }
            }
        }
        out
    }

    /// PLIRON: sink rematerializable-address defs into loop use blocks.
    ///
    /// `tls_value`/`symbol_value`/`func_addr` lower to a `lea`/`movsym`
    /// (plus at most one fixed TLS-segment load on COFF/ELF-IE): pure,
    /// non-trapping, identical on every execution. When such a def sits
    /// outside a loop while all of its uses sit inside, its live range
    /// spans every back edge — holding a register hostage for the whole
    /// loop and forcing regalloc2 boundary moves at each region crossing
    /// (count_alpha's `mov %rbp,%rdx`/`mov %rdx,%rbp` pairs around the
    /// `__pliron_eh` check path). The pliron-side `splink` pass does this
    /// for the CLIF pipeline, but the egraph elaborator re-hoists these
    /// ops as loop-invariant — so repeat the sinking here, post-egraph.
    /// x86-64 only (`x64`): there the clone is one RIP-relative `lea`; on
    /// aarch64 it is `adrp` + `add` per loop iteration (pulldown-cmark's
    /// per-byte escape scan; LLVM hoists). `PLIRON_REMATSINK=1` sinks on
    /// every target, `=0` nowhere.
    /// PLIRON: sink one-instruction constants into the loops that use them
    /// when the loop contains a call (`PLIRON_CONSTSINK=1`, aarch64).
    ///
    /// pliron's licm hoists every constant out of every loop, and the
    /// egraph places them at the loop-invariant point too. Across a loop
    /// with a call, each one then needs a callee-saved register or a spill
    /// slot for the whole loop: regex's `Utf8Sequences::next` defined ~40
    /// masks and bounds in its entry block and spilled most of them (472
    /// bytes of spill slots). A `movz`/`movn`/`orr` at the use is cheaper.
    /// Loops without calls keep hoisted constants (SipHash's magics).
    fn const_sink(&mut self) {
        use crate::ir::{InstructionData, Opcode, Value};
        use crate::{FxHashMap, FxHashSet};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_CONSTSINK_OLD").as_deref() == Ok("1")) {
            return;
        }
        // One aarch64 instruction: `movz`/`movn` (one non-zero halfword in
        // `v` or `!v`) or `orr` with a bitmask immediate.
        #[cfg(feature = "arm64")]
        fn bitmask_imm(v: u64, bits: u32) -> bool {
            crate::isa::aarch64::inst::ImmLogic::maybe_from_u64(
                v,
                if bits > 32 { crate::ir::types::I64 } else { crate::ir::types::I32 },
            )
            .is_some()
        }
        // PLIRON: CONSTSINK is aarch64-tuned; without the arm64 ISA
        // compiled in, no bitmask-immediate oracle exists.
        #[cfg(not(feature = "arm64"))]
        fn bitmask_imm(_v: u64, _bits: u32) -> bool {
            false
        }
        fn one_inst(v: u64, bits: u32) -> bool {
            let m = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let halves = |x: u64| (0..4).filter(|k| (x >> (16 * k)) & 0xffff != 0).count() <= 1;
            halves(v & m) || halves(!v & m) || bitmask_imm(v & m, bits)
        }
        let mut cands: Vec<crate::ir::Inst> = Vec::new();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                if let InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } = self.func.dfg.insts[i] {
                    let ty = self.func.dfg.ctrl_typevar(i);
                    if ty.is_int() && ty.bits() <= 64 && one_inst(imm.bits() as u64, ty.bits()) {
                        cands.push(i);
                    }
                }
            }
        }
        if cands.is_empty() {
            return;
        }
        self.compute_cfg();
        self.compute_loop_analysis();
        // Loops that contain a call (in any nested block).
        let mut calls: FxHashSet<crate::loop_analysis::Loop> = FxHashSet::default();
        for b in self.func.layout.blocks() {
            if !self.func.layout.block_insts(b).any(|i| self.func.dfg.insts[i].opcode().is_call()) {
                continue;
            }
            let mut lp = self.loop_analysis.innermost_loop(b);
            while let Some(l) = lp {
                calls.insert(l);
                lp = self.loop_analysis.loop_parent(l);
            }
        }
        if calls.is_empty() {
            return;
        }
        let cset: FxHashSet<crate::ir::Inst> = cands.iter().copied().collect();
        // Where a constant used in `b` should live: walk out from `b`'s
        // innermost loop to the first loop holding the def; if a calling
        // loop lies between, the copy goes just inside the outermost such
        // calling loop -- in `b` itself, or in the preheader of the
        // call-free loop that `b` sits in within it (a hot inner scan keeps
        // its constant hoisted).
        let target = |this: &Self, db: crate::ir::Block, b: crate::ir::Block| -> Option<crate::ir::Block> {
            let mut chain = Vec::new();
            let mut lp = this.loop_analysis.innermost_loop(b);
            while let Some(l) = lp {
                if this.loop_analysis.is_in_loop(db, l) {
                    break;
                }
                chain.push(l);
                lp = this.loop_analysis.loop_parent(l);
            }
            let j = chain.iter().rposition(|l| calls.contains(l))?;
            if j == 0 {
                return Some(b);
            }
            // Preheader of chain[j - 1]: its header's single outside pred,
            // ending in a plain jump.
            let inner = chain[j - 1];
            let h = this.loop_analysis.loop_header(inner);
            let mut outside = this
                .cfg
                .pred_iter(h)
                .filter(|p| !this.loop_analysis.is_in_loop(p.block, inner));
            let p = outside.next()?;
            if outside.next().is_some()
                || !matches!(this.func.dfg.insts[p.inst], InstructionData::Jump { .. })
            {
                return None;
            }
            Some(p.block)
        };
        // (const inst, target block) -> the use blocks it serves.
        let mut sink: FxHashMap<(crate::ir::Inst, crate::ir::Block), Vec<crate::ir::Block>> =
            FxHashMap::default();
        for b in self.func.layout.blocks() {
            if self.loop_analysis.innermost_loop(b).is_none() {
                continue;
            }
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    let Some(d) = self.func.dfg.value_def(v).inst() else {
                        continue;
                    };
                    if !cset.contains(&d) {
                        continue;
                    }
                    let Some(db) = self.func.layout.inst_block(d) else {
                        continue;
                    };
                    if db == b {
                        continue;
                    }
                    let Some(t) = target(self, db, b) else {
                        continue;
                    };
                    let e = sink.entry((d, t)).or_default();
                    if !e.contains(&b) {
                        e.push(b);
                    }
                }
            }
        }
        let mut n = 0;
        for ((d, t), bs) in sink {
            let old = self.func.dfg.first_result(d);
            let data = self.func.dfg.insts[d];
            let ni = self.func.dfg.make_inst(data);
            let ctv = self.func.dfg.ctrl_typevar(d);
            self.func.dfg.make_inst_results(ni, ctv);
            // At the top: `t` may itself be one of the use blocks.
            match self.func.layout.first_inst(t) {
                Some(first) => self.func.layout.insert_inst(ni, first),
                None => self.func.layout.append_inst(ni, t),
            }
            let nv = self.func.dfg.first_result(ni);
            for b in bs {
                for i in self.func.layout.block_insts(b).collect::<Vec<_>>() {
                    if i == ni {
                        continue;
                    }
                    let f = &mut self.func.dfg;
                    let raw: Vec<Value> =
                        f.inst_values(i).filter(|&v| f.resolve_aliases(v) == old).collect();
                    if !raw.is_empty() {
                        f.map_inst_values(i, |v| if raw.contains(&v) { nv } else { v });
                    }
                }
            }
            n += 1;
        }
        // Originals left without uses are dropped by later DCE-free
        // lowering anyway (an unused pure def emits nothing).
        let _ = n;
    }

    /// PLIRON: constants that are only branch arguments on a loop exit
    /// edge move onto that edge (`PLIRON_EXITCONST=0` disables). The
    /// egraph rematerializes constants in the block that uses them, and for
    /// a branch argument that is the latch: pulldown-cmark's `parse_block`
    /// scan loop materialized the exit path's `(255, 0, 0, 0)` on every
    /// byte. A new edge block holds them and jumps to the exit target.
    fn exit_const_sink(&mut self) {
        use crate::ir::{BlockArg, BlockCall, InstBuilder, InstructionData, Opcode, Value};
        use crate::cursor::{Cursor, FuncCursor};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_EXITCONST").as_deref() != Ok("0")) {
            return;
        }
        // Only worth the analyses when some brif passes a constant.
        let mut any = false;
        'scan: for b in self.func.layout.blocks() {
            if let Some(t) = self.func.layout.last_inst(b)
                && let InstructionData::Brif { blocks, .. } = self.func.dfg.insts[t]
            {
                for bc in blocks {
                    for a in bc.args(&self.func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a
                            && let Some(i) = self.func.dfg.value_def(v).inst()
                            && self.func.dfg.insts[i].opcode() == Opcode::Iconst
                        {
                            any = true;
                            break 'scan;
                        }
                    }
                }
            }
        }
        if !any {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();
        let mut uses: crate::FxHashMap<Value, u32> = crate::FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    *uses.entry(self.func.dfg.resolve_aliases(v)).or_default() += 1;
                }
            }
        }
        let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
        let mut n = 0;
        for b in blocks {
            let Some(lp) = self.loop_analysis.innermost_loop(b) else { continue };
            let Some(t) = self.func.layout.last_inst(b) else { continue };
            let InstructionData::Brif { blocks: [e0, e1], .. } = self.func.dfg.insts[t] else { continue };
            if e0.block(&self.func.dfg.value_lists) == e1.block(&self.func.dfg.value_lists) {
                continue;
            }
            for slot in 0..2 {
                let InstructionData::Brif { blocks, .. } = self.func.dfg.insts[t] else { unreachable!() };
                let bc = blocks[slot];
                let target = bc.block(&self.func.dfg.value_lists);
                if self.loop_analysis.is_in_loop(target, lp) {
                    continue;
                }
                let args: Vec<BlockArg> = bc.args(&self.func.dfg.value_lists).collect();
                // Every use of the constant is an argument of this edge (a
                // zero passed for three fields is one value used thrice).
                let in_args = |f: &crate::ir::Function, v: Value| {
                    args.iter().filter(|a| matches!(a, BlockArg::Value(x) if f.dfg.resolve_aliases(*x) == v)).count() as u32
                };
                let movable = |f: &crate::ir::Function, a: &BlockArg| -> Option<crate::ir::Inst> {
                    let BlockArg::Value(v) = *a else { return None };
                    let v = f.dfg.resolve_aliases(v);
                    let i = f.dfg.value_def(v).inst()?;
                    (f.dfg.insts[i].opcode() == Opcode::Iconst
                        && f.layout.inst_block(i) == Some(b)
                        && uses.get(&v).copied() == Some(in_args(f, v)))
                    .then_some(i)
                };
                let mut moves: Vec<crate::ir::Inst> = args.iter().filter_map(|a| movable(&self.func, a)).collect();
                moves.sort_unstable();
                moves.dedup();
                if moves.is_empty() {
                    continue;
                }
                let e = self.func.dfg.make_block();
                self.func.layout.append_block(e);
                for &i in &moves {
                    self.func.layout.remove_inst(i);
                    self.func.layout.append_inst(i, e);
                }
                FuncCursor::new(&mut self.func).at_bottom(e).ins().jump(target, &args);
                let dfg = &mut self.func.dfg;
                let dests = dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                dests[slot] = BlockCall::new(e, core::iter::empty(), &mut dfg.value_lists);
                n += 1;
            }
        }
        // The cached analyses describe the old CFG; the verifier and later
        // passes read them.
        if n > 0 {
            self.compute_cfg();
            self.compute_domtree();
            self.compute_loop_analysis();
        }
    }

    /// PLIRON (`PLIRON_DUPPARAM=1`, opt-in): two parameters of a block
    /// that receive the same value on every incoming edge are one value
    /// (LLVM's duplicate-phi elimination). The egraph proves values equal
    /// and passes the survivor for each, so a block can end up with
    /// `block454(v3069, v3071, v3072)` fed `(v2293, v2293, v2293)` on every
    /// edge (`encoding_rs::mem::check_str_for_latin1_and_bidi`): three
    /// registers and three moves per edge for one value. A parameter whose
    /// argument on an edge is the block's own parameter (a loop passing
    /// both back) counts as equal there when both sides are one of the
    /// pair. The later parameter becomes an alias of the earlier and its
    /// arguments are dropped. Edges with exception-payload arguments are
    /// left alone; at most four rounds.
    fn dup_param_elim(&mut self) {
        use crate::ir::{BlockArg, BlockCall, Value};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_DUPPARAM").as_deref() == Ok("1")) {
            return;
        }
        let entry = self.func.layout.entry_block();
        for _round in 0..4 {
            // Incoming edges per block: (branch inst, destination index).
            let mut incoming: crate::FxHashMap<crate::ir::Block, Vec<(crate::ir::Inst, usize)>> =
                crate::FxHashMap::default();
            for b in self.func.layout.blocks() {
                let Some(t) = self.func.layout.last_inst(b) else { continue };
                let f = &self.func;
                for (k, bc) in f.dfg.insts[t]
                    .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    let tb = bc.block(&f.dfg.value_lists);
                    if f.dfg.num_block_params(tb) >= 2 {
                        incoming.entry(tb).or_default().push((t, k));
                    }
                }
            }
            let mut changed = false;
            let mut blocks: Vec<crate::ir::Block> = incoming.keys().copied().collect();
            blocks.sort_unstable();
            for b in blocks {
                if Some(b) == entry {
                    continue;
                }
                let edges = &incoming[&b];
                let params: Vec<Value> = self.func.dfg.block_params(b).to_vec();
                let args: Vec<Vec<Option<Value>>> = edges
                    .iter()
                    .map(|&(t, k)| {
                        let f = &self.func;
                        let bc = f.dfg.insts[t].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[k];
                        bc.args(&f.dfg.value_lists)
                            .map(|a| match a {
                                BlockArg::Value(v) => Some(f.dfg.resolve_aliases(v)),
                                _ => None,
                            })
                            .collect()
                    })
                    .collect();
                if args.iter().any(|a| a.len() != params.len()) {
                    continue;
                }
                let mut dead = vec![false; params.len()];
                let mut repl: Vec<(Value, Value)> = Vec::new();
                for i in 0..params.len() {
                    if dead[i] {
                        continue;
                    }
                    for j in i + 1..params.len() {
                        if dead[j] || self.func.dfg.value_type(params[i]) != self.func.dfg.value_type(params[j]) {
                            continue;
                        }
                        let pair = [params[i], params[j]];
                        let same = args.iter().all(|a| match (a[i], a[j]) {
                            (Some(x), Some(y)) => x == y || (pair.contains(&x) && pair.contains(&y)),
                            _ => false,
                        });
                        if same {
                            dead[j] = true;
                            repl.push((params[j], params[i]));
                        }
                    }
                }
                if repl.is_empty() {
                    continue;
                }
                changed = true;
                // Drop the dead positions' arguments on every incoming edge.
                for &(t, k) in edges {
                    let dfg = &mut self.func.dfg;
                    let old: Vec<BlockArg> = {
                        let d = dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables);
                        d[k].args(&dfg.value_lists).collect()
                    };
                    let kept: Vec<BlockArg> =
                        old.into_iter().enumerate().filter(|(n, _)| !dead[*n]).map(|(_, a)| a).collect();
                    let nb = BlockCall::new(b, kept.into_iter(), &mut dfg.value_lists);
                    let d = dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                    d[k] = nb;
                }
                for &(dup, keep) in repl.iter().rev() {
                    self.func.dfg.remove_block_param(dup);
                    self.func.dfg.change_to_alias(dup, keep);
                }
            }
            if !changed {
                break;
            }
            self.func.dfg.resolve_all_aliases();
        }
    }

    /// PLIRON (`PLIRON_EDGECONST`, default `2` since 2026-11-22: `br_table`s only; `=1` also `brif`, `=0` off): constants that are only
    /// arguments of a conditional branch's or a `br_table`'s edges are
    /// materialized on those edges. Every argument of a branch is evaluated
    /// before it, so a `match` that passes a different tag to one join per
    /// arm (pulldown-cmark's `item_to_event`: eleven `movz` ahead of the
    /// jump table on every call, each arm then moving one of them into the
    /// join's parameter) executes all of them on every path. Each target
    /// entered by at least two edges gets a lowering edge block anyway;
    /// this makes it explicit and puts a copy of each constant it passes in
    /// it, which then lands in the parameter's register directly. Edges
    /// with the same target and arguments share one block. Loop exits are
    /// `exit_const_sink`'s and already moved.
    /// `=1` handles `brif` and `br_table`, `=2` `br_table` only.
    fn edge_const_sink(&mut self) {
        use crate::cursor::{Cursor, FuncCursor};
        use crate::ir::{BlockArg, BlockCall, InstBuilder, InstructionData, Opcode, Value};
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| {
            std::env::var("PLIRON_EDGECONST").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
        });
        if mode == 0 {
            return;
        }
        // `=3`: `brif` too, but only outside loops and not into a loop
        // header (regex's `Fsm::next_state` varint loop gained register
        // moves: +0.9% under `=1`, still with the loop rule alone).
        // A local analysis: the pass changes the CFG, and `self`'s must not
        // be left looking valid.
        let mut la = crate::loop_analysis::LoopAnalysis::new();
        if mode == 3 {
            let cfg = crate::flowgraph::ControlFlowGraph::with_function(&self.func);
            let dt = crate::dominator_tree::DominatorTree::with_function(&self.func, &cfg);
            la.compute(&self.func, &cfg, &dt);
        }
        let is_multi = |d: &InstructionData, b: crate::ir::Block, la: &crate::loop_analysis::LoopAnalysis| match d {
            InstructionData::Brif { .. } => mode == 1 || (mode == 3 && la.innermost_loop(b).is_none()),
            InstructionData::BranchTable { .. } => true,
            _ => false,
        };
        // Only worth a pass when some multi-way branch passes a constant.
        let mut cands = Vec::new();
        for b in self.func.layout.blocks() {
            let Some(t) = self.func.layout.last_inst(b) else { continue };
            if !is_multi(&self.func.dfg.insts[t], b, &la) {
                continue;
            }
            let f = &self.func;
            let has = f.dfg.insts[t]
                .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                .iter()
                .any(|bc| {
                    bc.args(&f.dfg.value_lists).any(|a| {
                        matches!(a, BlockArg::Value(v) if f.dfg.value_def(f.dfg.resolve_aliases(v)).inst()
                            .is_some_and(|i| f.dfg.insts[i].opcode() == Opcode::Iconst && f.layout.inst_block(i) == Some(b)))
                    })
                });
            if has {
                cands.push((b, t));
            }
        }
        if cands.is_empty() {
            return;
        }
        // Incoming edges per block (a `br_table` entry is one): a block
        // entered by one edge needs no edge block, the lowering puts the
        // moves at its head.
        let mut in_edges: crate::FxHashMap<crate::ir::Block, u32> = crate::FxHashMap::default();
        let mut uses: crate::FxHashMap<Value, u32> = crate::FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    *uses.entry(self.func.dfg.resolve_aliases(v)).or_default() += 1;
                }
                let f = &self.func;
                for bc in f.dfg.insts[i].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables) {
                    *in_edges.entry(bc.block(&f.dfg.value_lists)).or_default() += 1;
                }
            }
        }
        let mut n = 0;
        for (b, t) in cands {
            let dests: Vec<BlockCall> = {
                let f = &self.func;
                f.dfg.insts[t].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables).to_vec()
            };
            // Constants defined in `b` whose every use is an argument of
            // this branch.
            let mut in_args: crate::FxHashMap<Value, u32> = crate::FxHashMap::default();
            for bc in &dests {
                for a in bc.args(&self.func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        *in_args.entry(self.func.dfg.resolve_aliases(v)).or_default() += 1;
                    }
                }
            }
            let movable = |f: &crate::ir::Function, v: Value| -> bool {
                f.dfg.value_def(v).inst().is_some_and(|i| {
                    f.dfg.insts[i].opcode() == Opcode::Iconst
                        && f.layout.inst_block(i) == Some(b)
                        && uses.get(&v).copied() == in_args.get(&v).copied()
                })
            };
            // Groups of identical (target, args) edges that pass a movable
            // constant into a block with two or more predecessors.
            let mut groups: Vec<(crate::ir::Block, Vec<BlockArg>, Option<crate::ir::Block>)> = Vec::new();
            let mut slot_group: Vec<Option<usize>> = Vec::with_capacity(dests.len());
            for bc in &dests {
                let target = bc.block(&self.func.dfg.value_lists);
                let args: Vec<BlockArg> = bc.args(&self.func.dfg.value_lists).collect();
                let moves = args.iter().any(|a| matches!(a, BlockArg::Value(v) if movable(&self.func, self.func.dfg.resolve_aliases(*v))));
                // `=3`: not into a loop header either (a loop variable's
                // initial value).
                let into_loop = mode == 3
                    && matches!(self.func.dfg.insts[t], InstructionData::Brif { .. })
                    && la.is_loop_header(target).is_some();
                if !moves || into_loop || in_edges.get(&target).copied().unwrap_or(0) < 2 {
                    slot_group.push(None);
                    continue;
                }
                let g = match groups.iter().position(|(tb, ta, _)| *tb == target && *ta == args) {
                    Some(g) => g,
                    None => {
                        groups.push((target, args, None));
                        groups.len() - 1
                    }
                };
                slot_group.push(Some(g));
            }
            if groups.is_empty() {
                continue;
            }
            let mut moved: Vec<crate::ir::Inst> = Vec::new();
            let mut after = b;
            for g in groups.iter_mut() {
                let e = self.func.dfg.make_block();
                self.func.layout.insert_block_after(e, after);
                after = e;
                let mut cur = FuncCursor::new(&mut self.func).at_bottom(e);
                let mut new_args = Vec::with_capacity(g.1.len());
                for a in &g.1 {
                    let BlockArg::Value(v) = *a else {
                        new_args.push(*a);
                        continue;
                    };
                    let v = cur.func.dfg.resolve_aliases(v);
                    if !movable(cur.func, v) {
                        new_args.push(*a);
                        continue;
                    }
                    // One copy per argument: a constant passed for two
                    // parameters (`(1, 1)`) would otherwise keep both
                    // parameters from sharing its register.
                    let i = cur.func.dfg.value_def(v).inst().unwrap();
                    let InstructionData::UnaryImm { imm, .. } = cur.func.dfg.insts[i] else { unreachable!() };
                    let ty = cur.func.dfg.value_type(v);
                    moved.push(i);
                    let c = cur.ins().iconst(ty, imm);
                    new_args.push(BlockArg::Value(c));
                }
                cur.ins().jump(g.0, &new_args);
                g.2 = Some(e);
            }
            {
                let dfg = &mut self.func.dfg;
                let mut new_calls = Vec::with_capacity(groups.len());
                for g in &groups {
                    new_calls.push(BlockCall::new(g.2.unwrap(), core::iter::empty(), &mut dfg.value_lists));
                }
                let d = dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                for (slot, g) in slot_group.iter().enumerate() {
                    if let Some(g) = g {
                        d[slot] = new_calls[*g];
                    }
                }
            }
            moved.sort_unstable();
            moved.dedup();
            // A constant whose every use was an argument of a rewritten
            // edge is dead; one still passed on an edge left alone (a
            // target with one predecessor) stays.
            let mut rewritten: crate::FxHashMap<Value, u32> = crate::FxHashMap::default();
            for (bc, g) in dests.iter().zip(&slot_group) {
                if g.is_some() {
                    for a in bc.args(&self.func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            *rewritten.entry(self.func.dfg.resolve_aliases(v)).or_default() += 1;
                        }
                    }
                }
            }
            for i in moved {
                let v = self.func.dfg.first_result(i);
                if rewritten.get(&v) == in_args.get(&v) {
                    self.func.layout.remove_inst(i);
                }
            }
            n += 1;
        }
        if n > 0 {
            self.compute_cfg();
            self.compute_domtree();
            self.compute_loop_analysis();
        }
    }

    /// PLIRON: rematerializable-constant sinking (`PLIRON_CONSTSINK=1`,
    /// opt-in). `constdedup` and the block-cloning passes park one def
    /// per distinct constant at a dominating block — often the entry —
    /// and the compile-path egraph re-merges any clones a pipeline pass
    /// made, so a constant used only in deep bail arms pins a register
    /// across the whole function: encoding_rs's `utf8_valid_up_to`
    /// banked 0..=8 in x2-x11 and paid five callee-saved pairs for the
    /// ASCII loop's working set, where LLVM materializes a `mov` inside
    /// each cold exit and spills nothing.
    ///
    /// For every `iconst`/`f32const`/`f64const` def: when every use
    /// sits below one deeper common dominator T, move the def to T's
    /// top (no new instruction, only a shorter live range — but never
    /// into a deeper loop nest, which would re-materialize a licm-hoisted
    /// invariant per trip). When the uses share the def's own block or
    /// scatter over sibling subtrees, clone one copy into each use
    /// block just ahead of its earliest use — the same per-site
    /// rematerialization LLVM's spiller performs: uses that fold into
    /// an immediate operand cost nothing at isel, and edge-arg uses get
    /// their `mov` in the block that runs it. Use blocks sharing one
    /// innermost loop get a single shared copy at their in-loop common
    /// dominator instead, so one trip never pays more materializations
    /// than the banked def would.
    /// PLIRON (`PLIRON_X64_TLS_FS=1`): per-function set of `tls_value`
    /// instructions and result values whose surviving uses are strictly
    /// constant-offset loads/stores so x86-64 lowers them as
    /// `mov sym@GOTTPOFF(%rip), dst` + `%fs:[dst + off]`.
    fn x64_tls_fs_prep(&mut self, elf_opt: bool) {
        use crate::ir::{
            Block, Endianness, GlobalValueData, Inst, InstructionData, Opcode, Value, ValueDef,
        };
        use crate::FxHashMap;
        use crate::FxHashSet;

        PLIRON_TLS_FS_INSTS.with(|c| c.borrow_mut().clear());
        PLIRON_TLS_FS_VALS.with(|c| c.borrow_mut().clear());

        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !elf_opt || !*ON.get_or_init(|| std::env::var("PLIRON_X64_TLS_FS").as_deref() != Ok("0"))
        {
            return;
        }
        if self.func.layout.num_blocks() > 16384 {
            return;
        }

        // Collect all `tls_value` defs referencing TLS symbols.
        let mut tls_defs: Vec<(Inst, Value, Block, crate::ir::GlobalValue)> = Vec::new();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                if let InstructionData::UnaryGlobalValue {
                    opcode: Opcode::TlsValue,
                    global_value,
                } = self.func.dfg.insts[i]
                {
                    if matches!(
                        self.func.global_values[global_value],
                        GlobalValueData::Symbol { tls: true, .. }
                    ) {
                        let res = self
                            .func
                            .dfg
                            .resolve_aliases(self.func.dfg.first_result(i));
                        tls_defs.push((i, res, b, global_value));
                    }
                }
            }
        }
        if tls_defs.is_empty() {
            return;
        }
        let tls_set: FxHashSet<Value> = tls_defs.iter().map(|t| t.1).collect();
        let iconst_of = |dfg: &crate::ir::DataFlowGraph, v: Value| -> Option<i64> {
            let v = dfg.resolve_aliases(v);
            let ValueDef::Result(i, 0) = dfg.value_def(v) else {
                return None;
            };
            match dfg.insts[i] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            }
        };
        let foldable_mem = |dfg: &crate::ir::DataFlowGraph, inst: Inst, addr: Value, add: i32| -> bool {
            match dfg.insts[inst] {
                InstructionData::Load {
                    opcode: Opcode::Load | Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32,
                    arg,
                    flags,
                    offset,
                } => {
                    let ty = dfg.value_type(dfg.first_result(inst));
                    let f = dfg.mem_flags[flags];
                    dfg.resolve_aliases(arg) == addr
                        && f.notrap()
                        && !f.volatile()
                        && f.explicit_endianness() != Some(Endianness::Big)
                        && ty.is_int()
                        && !ty.is_vector()
                        && ty.bits() <= 64
                        && i32::from(offset).checked_add(add).is_some()
                }
                InstructionData::Store {
                    opcode: Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32,
                    args,
                    flags,
                    offset,
                } => {
                    let ty = dfg.value_type(args[0]);
                    let f = dfg.mem_flags[flags];
                    dfg.resolve_aliases(args[1]) == addr
                        && dfg.resolve_aliases(args[0]) != addr
                        && f.notrap()
                        && !f.volatile()
                        && f.explicit_endianness() != Some(Endianness::Big)
                        && ty.is_int()
                        && !ty.is_vector()
                        && ty.bits() <= 64
                        && i32::from(offset).checked_add(add).is_some()
                }
                _ => false,
            }
        };

        // Gather direct uses of each tls value and each 1-hop `iadd(tls, c)`.
        let mut uses: FxHashMap<Value, Vec<(Block, Inst)>> = FxHashMap::default();
        let mut iadd_info: FxHashMap<Value, (Value, i32)> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                let mut pushed: Option<Value> = None;
                for v in self.func.dfg.inst_values(i) {
                    let rv = self.func.dfg.resolve_aliases(v);
                    if tls_set.contains(&rv) {
                        uses.entry(rv).or_default().push((b, i));
                        pushed = Some(rv);
                    }
                }
                if let (
                    Some(tv),
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    },
                ) = (pushed, self.func.dfg.insts[i])
                {
                    let a0 = self.func.dfg.resolve_aliases(args[0]);
                    let a1 = self.func.dfg.resolve_aliases(args[1]);
                    let c = if a0 == tv {
                        iconst_of(&self.func.dfg, a1)
                    } else if a1 == tv {
                        iconst_of(&self.func.dfg, a0)
                    } else {
                        None
                    };
                    if let Some(c) = c.and_then(|c| i32::try_from(c).ok()) {
                        let res = self.func.dfg.resolve_aliases(self.func.dfg.first_result(i));
                        iadd_info.insert(res, (tv, c));
                    }
                }
            }
        }
        let mut iadd_uses: FxHashMap<Value, Vec<(Block, Inst)>> = FxHashMap::default();
        if !iadd_info.is_empty() {
            for b in self.func.layout.blocks() {
                for i in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(i) {
                        let rv = self.func.dfg.resolve_aliases(v);
                        if iadd_info.contains_key(&rv) {
                            iadd_uses.entry(rv).or_default().push((b, i));
                        }
                    }
                }
            }
        }

        self.compute_loop_analysis();
        let mut ok_insts: FxHashSet<Inst> = FxHashSet::default();
        let mut ok_vals: FxHashSet<Value> = FxHashSet::default();

        for (def_inst, res, home, gv) in tls_defs {
            let Some(u_list) = uses.get(&res) else {
                continue;
            };
            let home_level = self.loop_analysis.loop_level(home).level();
            let mut foldable = 0usize;
            let mut clone_uses: Vec<(Block, Inst)> = Vec::new();
            let mut bail = false;
            for &(ub, ui) in u_list {
                if foldable_mem(&self.func.dfg, ui, res, 0) {
                    foldable += 1;
                    continue;
                }
                if let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    ..
                } = self.func.dfg.insts[ui]
                {
                    let ires = self
                        .func
                        .dfg
                        .resolve_aliases(self.func.dfg.first_result(ui));
                    if let Some(&(_, add)) = iadd_info.get(&ires) {
                        let iu = iadd_uses.get(&ires);
                        let all_ok = iu.is_some_and(|xs| {
                            xs.iter()
                                .all(|&(_, mi)| foldable_mem(&self.func.dfg, mi, ires, add))
                        });
                        if all_ok {
                            foldable += 1;
                            continue;
                        }
                    }
                }
                // Clone non-foldable use into a separate `tls_value` when it
                // is outside `home`, not a terminator, and not deeper in a loop.
                if ub != home
                    && !self.func.dfg.insts[ui].opcode().is_terminator()
                    && self.loop_analysis.loop_level(ub).level() <= home_level
                    && clone_uses.len() < 8
                {
                    clone_uses.push((ub, ui));
                } else {
                    bail = true;
                    break;
                }
            }
            if bail || foldable == 0 {
                continue;
            }
            // Clone a raw `tls_value` per non-foldable use (not in `ok_insts`,
            // so it still lowers to ordinary `ElfTlsIe`).
            for (_ub, ui) in clone_uses {
                let ni = self
                    .func
                    .dfg
                    .make_inst(InstructionData::UnaryGlobalValue {
                        opcode: Opcode::TlsValue,
                        global_value: gv,
                    });
                let ptr_ty = self.func.dfg.value_type(res);
                self.func.dfg.make_inst_results(ni, ptr_ty);
                self.func.layout.insert_inst(ni, ui);
                let nv = self.func.dfg.first_result(ni);
                let raw: FxHashSet<Value> = self
                    .func
                    .dfg
                    .inst_values(ui)
                    .filter(|&v| self.func.dfg.resolve_aliases(v) == res)
                    .collect();
                for arg in self.func.dfg.inst_args_mut(ui) {
                    if raw.contains(arg) {
                        *arg = nv;
                    }
                }
            }
            ok_insts.insert(def_inst);
            ok_vals.insert(res);
        }

        PLIRON_TLS_FS_INSTS.with(|c| *c.borrow_mut() = ok_insts);
        PLIRON_TLS_FS_VALS.with(|c| *c.borrow_mut() = ok_vals);
    }

    fn pliron_constsink(&mut self) {
        use crate::ir::{Block, Inst, InstructionData, Opcode, Value};
        use crate::loop_analysis::Loop;
        use crate::{FxHashMap, FxHashSet};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static DBG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static CSMOVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static CSCLONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // PLIRON: on by default; `PLIRON_CONSTSINK_V=0` disables.
        if !*ON.get_or_init(|| std::env::var("PLIRON_CONSTSINK_V").as_deref() != Ok("0")) {
            return;
        }
        let dbg = *DBG.get_or_init(|| std::env::var_os("PLIRON_CSDBG").is_some());
        // PLIRON: bisection aids — `=0` disables the def-move /
        // remat-clone half of the pass (debug only).
        let csmove = *CSMOVE.get_or_init(|| std::env::var("PLIRON_CSMOVE").as_deref() != Ok("0"));
        let csclone = *CSCLONE.get_or_init(|| std::env::var("PLIRON_CSCLONE").as_deref() != Ok("0"));
        static CSEDGE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let csedge = *CSEDGE.get_or_init(|| std::env::var("PLIRON_CSEDGE").as_deref() != Ok("0"));
        if self.func.layout.num_blocks() > 16384 {
            return;
        }
        let is_const = |d: InstructionData| {
            matches!(
                d,
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    ..
                } | InstructionData::UnaryIeee32 { .. }
                    | InstructionData::UnaryIeee64 { .. }
            )
        };
        // aarch64 immediate encodability for the foldable-use test
        // below: `enc_add` covers add/sub/cmp (`Imm12`, or the negated
        // value — `icmp x, #-16` lowers to `cmn`); `enc_log` covers
        // `band`/`bor`/`bxor` bitmask immediates. Narrow logical ops
        // lower through the 32-bit form, so try both extensions.
        #[cfg(feature = "arm64")]
        fn enc_add(v: u64) -> bool {
            crate::isa::aarch64::inst::Imm12::maybe_from_u64(v).is_some()
                || crate::isa::aarch64::inst::Imm12::maybe_from_u64(v.wrapping_neg()).is_some()
        }
        #[cfg(not(feature = "arm64"))]
        fn enc_add(_v: u64) -> bool {
            false
        }
        #[cfg(feature = "arm64")]
        fn enc_log(v: u64, ty: crate::ir::Type) -> bool {
            use crate::isa::aarch64::inst::ImmLogic;
            if ty.bits() >= 32 {
                ImmLogic::maybe_from_u64(v, ty).is_some()
            } else {
                let s = 64 - ty.bits();
                let sext = (((v << s) as i64) >> s) as u32 as u64;
                ImmLogic::maybe_from_u64(v, crate::ir::types::I32).is_some()
                    || ImmLogic::maybe_from_u64(sext, crate::ir::types::I32).is_some()
            }
        }
        #[cfg(not(feature = "arm64"))]
        fn enc_log(_v: u64, _ty: crate::ir::Type) -> bool {
            false
        }
        // Does `u`'s use of `res` (an `iconst` of `bits` in `ty`) fold
        // into an aarch64 immediate operand at lowering? Only the
        // shapes checked here; every other use keeps the banked def.
        // For noncommutative ops the constant must sit in the RHS arg
        // — `isub c, x` and `cmp c, x` have no immediate encoding
        // (which is what keeps regex's hot-loop `mov #1<<32` banked).
        fn folds_imm(
            dfg: &crate::ir::DataFlowGraph,
            res: Value,
            bits: u64,
            ty: crate::ir::Type,
            u: Inst,
        ) -> bool {
            let (op, args, enc, rhs_only) = match dfg.insts[u] {
                InstructionData::Binary { opcode, args } => match opcode {
                    Opcode::Iadd => (opcode, args, enc_add(bits), false),
                    Opcode::Isub => (opcode, args, enc_add(bits), true),
                    Opcode::Band | Opcode::Bor | Opcode::Bxor => {
                        (opcode, args, enc_log(bits, ty), false)
                    }
                    Opcode::Ishl | Opcode::Ushr | Opcode::Sshr | Opcode::Rotl | Opcode::Rotr => {
                        (opcode, args, bits < 64, true)
                    }
                    _ => return false,
                },
                InstructionData::IntCompare { opcode, args, .. } => {
                    (opcode, args, enc_add(bits), true)
                }
                _ => return false,
            };
            let mut any = false;
            for (k, &v) in args.iter().enumerate() {
                if dfg.resolve_aliases(v) == res {
                    if rhs_only && k != 1 {
                        return false;
                    }
                    any = true;
                    // The immediate slot exists only for the plain
                    // add/sub/cmp/logic lowering: when the OTHER
                    // operand is itself fusible into a register-only
                    // form the constant needs a `mov` after all —
                    // `iadd` of an `imul` becomes `madd`, `iadd` of an
                    // `ishl`/`ushr` and `band`/`bor`/`bxor` of a
                    // constant shift/rotate or a `bnot` become the
                    // shifted/inverted-register forms (lower.isle
                    // `iadd_imul_*`, `iadd_ishl_*`, `iadd_ushr_*`,
                    // `*_lsl_op*`, `*_not_*`, all outranking the
                    // immediate rules). prost's `encoded_len_varint`
                    // (`(bits*9+73)/64`) cloned a per-trip
                    // `mov w_, #73` into every `madd` site of the
                    // encode loop (+65K on rust-protobuf).
                    let sib = dfg.resolve_aliases(args[1 - k]);
                    if let Some(si) = dfg.value_def(sib).inst() {
                        let fused = match dfg.insts[si].opcode() {
                            Opcode::Imul => op == Opcode::Iadd,
                            Opcode::Ishl | Opcode::Ushr => {
                                op == Opcode::Iadd
                                    || matches!(op, Opcode::Band | Opcode::Bor | Opcode::Bxor)
                            }
                            Opcode::Sshr | Opcode::Rotl | Opcode::Rotr | Opcode::Bnot => {
                                matches!(op, Opcode::Band | Opcode::Bor | Opcode::Bxor)
                            }
                            _ => false,
                        };
                        if fused {
                            return false;
                        }
                    }
                }
            }
            any && enc
        }
        // A terminator use of `res` in block `ub` is cheap only when
        // the const rides a rare transition, not the loop's main
        // flow — LLVM's per-edge remat into a rarely-run pred (utf8's
        // bail `jump block276`). The clone lands at the use block's
        // top, so a block on a trip's main path pays the
        // materialization per iteration (regex's `next_state` fed two
        // zeros on an internal jump — +305K `movz`s). Cheap means the
        // block dominates no latch of its innermost loop and every
        // carrying edge leaves that loop or feeds a latch (see
        // below). A selector arg (`brif` cond, `br_table` index)
        // always needs the register and never counts cheap.
        fn term_cheap(
            dfg: &crate::ir::DataFlowGraph,
            cfg: &crate::flowgraph::ControlFlowGraph,
            dt: &crate::dominator_tree::DominatorTree,
            la: &crate::loop_analysis::LoopAnalysis,
            layout: &crate::ir::Layout,
            res: Value,
            u: Inst,
            ub: Block,
        ) -> bool {
            let d = &dfg.insts[u];
            match d {
                InstructionData::Brif { arg, .. }
                | InstructionData::BranchTable { arg, .. } => {
                    if dfg.resolve_aliases(*arg) == res {
                        return false;
                    }
                }
                // `res` as a call or return operand of a terminator
                // (`try_call` counts as one: it has exception edges):
                // the value goes in a register per execution, like any
                // other non-edge use — never the free edge-arg remat
                // this routine prices. brotli's
                // `SetCost(model, 704, .., 0)` inside
                // `BrotliCreateHqZopfliBackwardReferences`'s loop
                // cloned a per-trip `mov` into its call arms.
                InstructionData::TryCall { args, .. }
                | InstructionData::TryCallIndirect { args, .. }
                | InstructionData::MultiAry { args, .. } => {
                    if args
                        .as_slice(&dfg.value_lists)
                        .iter()
                        .any(|&a| dfg.resolve_aliases(a) == res)
                    {
                        return false;
                    }
                }
                _ => {}
            }
            // The latches of `ub`'s innermost loop: back-edge sources,
            // the preds of the header dominated by it.
            let mut latches: FxHashSet<Block> = FxHashSet::default();
            if let Some(l) = la.innermost_loop(ub) {
                let h = la.loop_header(l);
                for p in cfg.pred_iter(h) {
                    let pb = p.block;
                    if dt.dominates(h, pb, layout) {
                        latches.insert(pb);
                    }
                }
                // `ub` dominates a latch: every trip through that
                // back edge ran `ub` first — the copy pays the loop's
                // main path (regex's `next_state`, `c_utf8_seq`).
                if latches.iter().any(|&p| dt.dominates(ub, p, layout)) {
                    return false;
                }
                // Nor may a carrying edge feed a latch: that routes
                // the copy into the back-edge flow, so it
                // materializes every trip the same way
                // (`c_utf8_seq`'s `iconst` args into latch blocks —
                // +103K). An edge into a plain in-loop block is fine
                // — those are the rare transition paths that pay for
                // this (encoding_rs's utf8 bail edge `jump
                // block276`).
                if !d
                    .branch_destination(&dfg.jump_tables, &dfg.exception_tables)
                    .iter()
                    .all(|bc| {
                        let carries = bc
                            .args(&dfg.value_lists)
                            .any(|a| match a {
                                crate::ir::BlockArg::Value(v) => {
                                    dfg.resolve_aliases(v) == res
                                }
                                _ => false,
                            });
                        !carries || !latches.contains(&bc.block(&dfg.value_lists))
                    })
                {
                    return false;
                }
            }
            true
        }
        // Is `ub` off its innermost loop's cyclic path — it dominates
        // no latch, so no trip is guaranteed to run it (utf8's bail
        // preds). A block on the main path dominates a back-edge
        // source: every trip through the loop ran it (Zopfli's loop
        // bodies). The block-level version of `term_cheap`'s test.
        fn off_path(
            cfg: &crate::flowgraph::ControlFlowGraph,
            dt: &crate::dominator_tree::DominatorTree,
            la: &crate::loop_analysis::LoopAnalysis,
            layout: &crate::ir::Layout,
            ub: Block,
        ) -> bool {
            if let Some(l) = la.innermost_loop(ub) {
                let h = la.loop_header(l);
                for p in cfg.pred_iter(h) {
                    let pb = p.block;
                    if dt.dominates(h, pb, layout) && dt.dominates(ub, pb, layout) {
                        return false;
                    }
                }
            }
            true
        }
        // One pass: candidate defs in layout order, plus every use site
        // per def (args resolved through aliases, in layout order so a
        // block's sites arrive inst-ordered and contiguous).
        let mut defs: Vec<Inst> = Vec::new();
        let mut sites: FxHashMap<Inst, Vec<(Block, Inst)>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                if is_const(self.func.dfg.insts[i]) {
                    defs.push(i);
                }
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    let Some(d) = self.func.dfg.value_def(v).inst() else {
                        continue;
                    };
                    if is_const(self.func.dfg.insts[d]) {
                        sites.entry(d).or_default().push((b, i));
                    }
                }
            }
        }
        if defs.is_empty() {
            return;
        }
        self.compute_domtree();
        self.compute_loop_analysis();
        // Dominator-tree depth, memoized (entry = 0).
        let mut memo: FxHashMap<Block, u32> = FxHashMap::default();
        fn depth(
            b: Block,
            dt: &crate::dominator_tree::DominatorTree,
            memo: &mut FxHashMap<Block, u32>,
        ) -> Option<u32> {
            if let Some(&d) = memo.get(&b) {
                return Some(d);
            }
            let d = match dt.idom(b) {
                Some(p) if p != b => depth(p, dt, memo)? + 1,
                _ => 0,
            };
            memo.insert(b, d);
            Some(d)
        }
        fn ncd(
            mut a: Block,
            mut b: Block,
            dt: &crate::dominator_tree::DominatorTree,
            memo: &mut FxHashMap<Block, u32>,
        ) -> Option<Block> {
            let mut da = depth(a, dt, memo)?;
            let mut db = depth(b, dt, memo)?;
            while da > db {
                a = dt.idom(a)?;
                da -= 1;
            }
            while db > da {
                b = dt.idom(b)?;
                db -= 1;
            }
            while a != b {
                a = dt.idom(a)?;
                b = dt.idom(b)?;
            }
            Some(a)
        }
        let mut n = 0;
        for d in defs {
            let Some(home) = self.func.layout.inst_block(d) else {
                continue;
            };
            let res = self
                .func
                .dfg
                .resolve_aliases(self.func.dfg.first_result(d));
            let Some(sites) = sites.get(&d) else { continue };
            if sites.is_empty() {
                continue;
            }
            let home_level = self.loop_analysis.loop_level(home).level();
            let mut groups: Vec<(Block, Vec<Inst>)> = Vec::new();
            for &(b, u) in sites {
                match groups.last_mut() {
                    Some((gb, us)) if *gb == b => us.push(u),
                    _ => groups.push((b, vec![u])),
                }
            }
            // Whether any use actually consumes the constant as a
            // register operand decides both the move below and every
            // clone further down, so the fold machinery is defined
            // ahead of both.
            let data = self.func.dfg.insts[d];
            let ctv = self.func.dfg.ctrl_typevar(d);
            let (cbits, cty) = match data {
                InstructionData::UnaryImm { imm, .. } => {
                    let m = if ctv.bits() >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << ctv.bits()) - 1
                    };
                    (Some(imm.bits() as u64 & m), ctv)
                }
                _ => (None, ctv),
            };
            // `layout` goes in as an argument: the closure must not
            // capture `self.func`, which the rewrite mutates below.
            let cheap_use = |dfg: &crate::ir::DataFlowGraph,
                             layout: &crate::ir::Layout,
                             ub: Block,
                             ui: Inst|
             -> bool {
                if dfg.insts[ui].opcode().is_terminator() {
                    return term_cheap(
                        dfg,
                        &self.cfg,
                        &self.domtree,
                        &self.loop_analysis,
                        layout,
                        res,
                        ui,
                        ub,
                    );
                }
                let Some(bits) = cbits else { return false };
                folds_imm(dfg, res, bits, cty, ui)
            };
            // A use whose constant folds into an aarch64 immediate is
            // cheap wherever the def sits — the banked def serves it
            // for free too. Only a genuine edge-arg use (a cheap
            // terminator under `term_cheap`) gains anything from a
            // closer copy: it needs the constant in a register, and
            // the clone moves that materialization onto a rare path.
            let edge_use = |dfg: &crate::ir::DataFlowGraph,
                            layout: &crate::ir::Layout,
                            ub: Block,
                            ui: Inst|
             -> bool {
                dfg.insts[ui].opcode().is_terminator()
                    && cheap_use(dfg, layout, ub, ui)
            };
            // Does a use need the constant in a register at all? A
            // non-cheap operand does; a cheap terminator arg does (the
            // edge carries it); a fold-immediate use does not — the
            // banked def serves it for free already, so relocating or
            // cloning for it alone buys nothing and only perturbs the
            // register allocation (brotli's Zopfli loops shuffled every
            // in-loop live range over fold-imm clones of `2`/`1`/`128`,
            // +336K executed as reloads and per-trip remats).
            let materializes = |dfg: &crate::ir::DataFlowGraph,
                                layout: &crate::ir::Layout,
                                ub: Block,
                                ui: Inst|
             -> bool {
                !cheap_use(dfg, layout, ub, ui) || edge_use(dfg, layout, ub, ui)
            };
            let home_group = groups.iter().position(|&(b, _)| b == home);
            if home_group.is_none() {
                // Every use sits strictly below: the deepest position
                // still dominating them all is their common dominator (a
                // branch-arg use counts at its own block — the def must
                // dominate the edge's tail). Moving there adds nothing
                // unless some use reads the value in a register.
                let mut target = groups[0].0;
                let mut ok = self.domtree.is_reachable(target)
                    && groups.iter().any(|&(b, ref us)| {
                        us.iter().any(|&ui| {
                            materializes(&self.func.dfg, &self.func.layout, b, ui)
                        })
                    });
                for &(b, _) in &groups[1..] {
                    if !self.domtree.is_reachable(b) {
                        ok = false;
                        break;
                    }
                    match ncd(target, b, &self.domtree, &mut memo) {
                        Some(t) => target = t,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && target != home && csmove
                    && self.loop_analysis.loop_level(target).level() <= home_level
                {
                    if let Some(anchor) = self.func.layout.first_inst(target) {
                        self.func.layout.remove_inst(d);
                        self.func.layout.insert_inst(d, anchor);
                        n += 1;
                        continue;
                    }
                }
            }
            if !csclone {
                continue;
            }
            // The uses either share the def's own block or are scattered
            // under sibling subtrees: rematerialize a copy per use site,
            // just ahead of the site's earliest use. Use args reach `res`
            // possibly through aliases; collect the raw spellings once
            // so the rewrite can match them directly.
            let mut raw: FxHashSet<Value> = FxHashSet::default();
            for &(_, u) in sites {
                raw.extend(
                    self.func
                        .dfg
                        .inst_values(u)
                        .filter(|&v| self.func.dfg.resolve_aliases(v) == res),
                );
            }
            // Partition the other use blocks by innermost loop.
            // Top-level uses clone per block; blocks sharing one loop
            // share a single copy at their common dominator, so one
            // trip can never pay more materializations than the banked
            // def would (regex's `cached_state` otherwise doubled a
            // `mov #1<<32` in its DFA loop, +215K executed movs).
            //
            // Deeper than `home` a block keeps the banked def unless
            // every use in it is cheap: an edge arg in a block off
            // its loop's main path (LLVM's per-edge remat —
            // utf8's bail preds) or an operand that folds into an
            // aarch64 immediate at lowering (`band #0x8080..`,
            // `cmp #0`, `add #16`) and so costs nothing wherever the
            // copy lands.
            // A deeper-loop clone is only a win when the banked def
            // dies outright — every use then got a strictly-closer
            // copy and the clone is pure live-range shortening
            // (encoding_rs's utf8 bail path). If any deeper group has
            // a non-cheap use the banked register survives anyway, and
            // a partial clone just adds per-trip materializations on
            // top of it (regex's `c_utf8_seq` bled +129K that way).
            let deep_cheap = groups.iter().all(|&(u, ref us)| {
                u == home
                    || self.loop_analysis.loop_level(u).level() <= home_level
                    || us.iter()
                        .all(|&ui| cheap_use(&self.func.dfg, &self.func.layout, u, ui))
            });
            let mut by_loop: FxHashMap<Option<Loop>, Vec<usize>> = FxHashMap::default();
            for (gi, &(u, _)) in groups.iter().enumerate() {
                if u != home {
                    by_loop
                        .entry(self.loop_analysis.innermost_loop(u))
                        .or_default()
                        .push(gi);
                }
            }
            let remat = |func: &mut crate::ir::Function, anchor: Inst| -> Value {
                let ni = func.dfg.make_inst(data);
                func.dfg.make_inst_results(ni, ctv);
                func.layout.insert_inst(ni, anchor);
                func.dfg.first_result(ni)
            };
            if dbg {
                use alloc::string::ToString as _;
                let imm = match data {
                    InstructionData::UnaryImm { imm, .. } => alloc::format!("{}", imm.bits() as i64),
                    _ => "?".to_string(),
                };
                let gs: Vec<alloc::string::String> = groups
                    .iter()
                    .map(|&(u, ref us)| {
                        let cheap: Vec<bool> = us
                            .iter()
                            .map(|&ui| cheap_use(&self.func.dfg, &self.func.layout, u, ui))
                            .collect();
                        alloc::format!(
                            "{u}@L{}{}{}({:?})[{}]",
                            self.loop_analysis.loop_level(u).level(),
                            if off_path(&self.cfg, &self.domtree, &self.loop_analysis, &self.func.layout, u) { ":op" } else { "" },
                            if self.func.layout.is_cold(u) { ":cold" } else { "" },
                            cheap,
                            us.iter()
                                .map(|&ui| alloc::format!("{}", self.func.dfg.insts[ui].opcode()))
                                .collect::<Vec<_>>()
                                .join(",")
                        )
                    })
                    .collect();
                eprintln!(
                    "cs {} def {d} {res}={} home {home}@L{home_level} dc={deep_cheap} groups [{}]",
                    self.func.name,
                    imm,
                    gs.join(" ")
                );
            }
            // A group is served when a copy lands where it replaces a
            // use that reads the constant in a register — or where the
            // copy's materialization can never cost a trip of the
            // loop's main path. Same- or shallower-level blocks clone
            // only when a use materializes the register (a fold-only
            // group's clone is pure allocation noise); deeper blocks
            // clone only when every use there is cheap — an edge arg
            // that `term_cheap` already proved rides a rare
            // transition, or an operand that folds into an aarch64
            // immediate at lowering (`band #0x8080..`, `cmp #0`,
            // `add #16`) and so costs nothing wherever the copy
            // lands.
            //
            // Clone only when the banked def cannot stay live in a
            // loop: every NON-home group must be servable — the copies
            // then cover all out-of-block uses. A surviving def serves
            // only its own block (`home`), so its range shrinks to a
            // few instructions either way — a full kill (utf8's
            // constants `0..=8`, freed from `x2..x11`) or a def that
            // dies right after its last same-block use. A clone on a
            // def that survives into another block is pure overhead:
            // the register stays pinned and every copy adds a
            // materialization plus allocation noise (brotli's
            // `literal_cost` partial clones, +357K executed). A
            // deeper group with a non-cheap use likewise keeps the
            // banked register alive on the hot path, so coverage must
            // be total.
            //
            // When the def dies outright (no home use) an all-cheap
            // deeper group is enough: each copy is the last
            // materializer for its block. When it survives at home,
            // the register is freed anyway — deeper clones then pay
            // off only on paths a trip can skip, so require
            // `off_path`/`cold` too (a main-path copy would just be a
            // per-trip `mov` whose value folds unused — brotli's
            // dispatch arms). And survival is only worth it when the
            // home uses are themselves cheap: a `call`/`store`/`umin`
            // operand keeps a real register read at home on top of
            // the copies (literal_cost's dispatch defs).
            let survive = home_group.is_some();
            let killable = groups.iter().all(|&(u, ref us)| {
                if u == home {
                    return us
                        .iter()
                        .all(|&ui| cheap_use(&self.func.dfg, &self.func.layout, u, ui));
                }
                if self.loop_analysis.loop_level(u).level() > home_level {
                    csedge
                        && us.iter().all(|&ui| {
                            cheap_use(&self.func.dfg, &self.func.layout, u, ui)
                        })
                        && (!survive
                            || off_path(
                                &self.cfg,
                                &self.domtree,
                                &self.loop_analysis,
                                &self.func.layout,
                                u,
                            )
                            || self.func.layout.is_cold(u))
                } else {
                    us.iter().any(|&ui| {
                        materializes(&self.func.dfg, &self.func.layout, u, ui)
                    })
                }
            });
            if !killable {
                continue;
            }
            let mut cloned = false;
            let mut served = 0;
            for (lp, gis) in by_loop {
                // A multi-block loop group's copies merge at the
                // group's common dominator (always inside the loop:
                // its header dominates every member). Anything else —
                // a lone block, top-level uses, a failed or `home`
                // NCD — keeps one copy per use block.
                let shared = if lp.is_some() && gis.len() > 1 {
                    let mut t = groups[gis[0]].0;
                    let mut ok = t != home;
                    for &gi in &gis[1..] {
                        match ncd(t, groups[gi].0, &self.domtree, &mut memo) {
                            Some(x) => t = x,
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    (ok && t != home).then_some(t)
                } else {
                    None
                };
                match shared {
                    Some(t)
                        if self.loop_analysis.loop_level(t).level() <= home_level
                            && gis.iter().any(|&gi| {
                                groups[gi].1.iter().any(|&ui| {
                                    materializes(
                                        &self.func.dfg,
                                        &self.func.layout,
                                        groups[gi].0,
                                        ui,
                                    )
                                })
                            }) =>
                    {
                        // If the dominator is itself a use block, land
                        // ahead of its earliest use; else at its top.
                        let anchor = gis
                            .iter()
                            .find(|&&gi| groups[gi].0 == t)
                            .map(|&gi| groups[gi].1[0])
                            .or_else(|| self.func.layout.first_inst(t));
                        let Some(anchor) = anchor else { continue };
                        if dbg {
                            eprintln!("cs   clone {res} shared at {t}@L{}", self.loop_analysis.loop_level(t).level());
                        }
                        let nv = remat(&mut self.func, anchor);
                        for &gi in &gis {
                            for &ui in &groups[gi].1 {
                                self.func
                                    .dfg
                                    .map_inst_values(ui, |v| if raw.contains(&v) { nv } else { v });
                            }
                        }
                        cloned = true;
                        served += gis.len();
                    }
                    _ => {
                        // A failed/deeper NCD falls back to one copy
                        // per use block (still guarded below).
                        for &gi in &gis {
                            let (u, ref us) = groups[gi];
                            // The same test the `killable` gate
                            // applied: every use in a deeper block
                            // must be cheap — a real register use (a
                            // call arg, `isub`'s LHS) keeps the banked
                            // def alive and was already refused above
                            // (brotli's Zopfli inner loops: 26 folded
                            // `ishl` clones of `2` per block into
                            // L2/L3 shuffled every in-loop live
                            // range — +236K executed as
                            // reloads/remats; regex's `cached_state`
                            // sank a `mov #1<<32` into an inner slice
                            // loop — +215K movs). The banked def
                            // keeps serving the rest.
                            if self.loop_analysis.loop_level(u).level() > home_level {
                                if !csedge
                                    || !us.iter().all(|&ui| {
                                        cheap_use(&self.func.dfg, &self.func.layout, u, ui)
                                    })
                                {
                                    continue;
                                }
                            } else if !us.iter().any(|&ui| {
                                materializes(&self.func.dfg, &self.func.layout, u, ui)
                            }) {
                                // Same- or shallower-level block where
                                // every use folds the constant into an
                                // immediate: the banked def already
                                // serves those for free, so the clone
                                // only renames a dead register and
                                // perturbs allocation.
                                continue;
                            }
                            if dbg {
                                eprintln!("cs   clone {res} per-block at {u}@L{} before {us0:?}", self.loop_analysis.loop_level(u).level(), us0 = us[0]);
                            }
                            let nv = remat(&mut self.func, us[0]);
                            for &ui in &groups[gi].1 {
                                self.func
                                    .dfg
                                    .map_inst_values(ui, |v| if raw.contains(&v) { nv } else { v });
                            }
                            served += 1;
                            cloned = true;
                        }
                    }
                }
            }
            let all_served = served == groups.len() - usize::from(home_group.is_some());
            if let Some(hg) = home_group {
                // The def keeps serving its in-block uses: slide it down
                // to the first of them.
                let first_use = groups[hg].1[0];
                if csmove && self.func.layout.next_inst(d) != Some(first_use) {
                    self.func.layout.remove_inst(d);
                    self.func.layout.insert_inst(d, first_use);
                    cloned = true;
                }
            } else if all_served {
                // Every use got a closer copy: the banked def is dead.
                self.func.layout.remove_inst(d);
                self.func.dfg.clear_results(d);
            }
            n += usize::from(cloned);
        }
        if n > 0 {
            self.compute_cfg();
            self.compute_domtree();
            self.compute_loop_analysis();
        }
    }

    /// PLIRON: re-issue a load near a distant use instead of keeping its
    /// value live (`PLIRON_LOADREMAT=1`, opt-in; `PLIRON_LOADREMAT_DIST`
    /// instructions, default 48). Within one block, when nothing between the
    /// previous copy and the use can write memory (no store, call, atomic
    /// or fence), the same `notrap` load reads the same value. blake3's
    /// `compress_pre` loads its 16 message words once, uses each once per
    /// round for 7 rounds, and with 16 state words also live spilled and
    /// reloaded them (67 stack loads and 16 stores; LLVM 44 and 21). A
    /// fresh load from the input block costs what a reload costs and needs
    /// no spill store.
    fn load_remat(&mut self) {
        use crate::ir::{InstructionData, Opcode, Value};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static DIST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_LOADREMAT").as_deref() == Ok("1")) {
            return;
        }
        let dist = *DIST.get_or_init(|| {
            std::env::var("PLIRON_LOADREMAT_DIST").ok().and_then(|s| s.parse().ok()).unwrap_or(48)
        });
        let blocks: Vec<crate::ir::Block> = self.func.layout.blocks().collect();
        for b in blocks {
            let insts: Vec<crate::ir::Inst> = self.func.layout.block_insts(b).collect();
            if insts.len() < 2 * dist {
                continue;
            }
            // Position of the latest memory writer before each index.
            let writes = |op: Opcode| op.can_store() || op.is_call() || op.other_side_effects();
            let mut last_write = vec![usize::MAX; insts.len() + 1];
            let mut lw = usize::MAX;
            for (k, &i) in insts.iter().enumerate() {
                last_write[k] = lw;
                if writes(self.func.dfg.insts[i].opcode()) {
                    lw = k;
                }
            }
            for (k, &l) in insts.iter().enumerate() {
                let InstructionData::Load { opcode, .. } = self.func.dfg.insts[l] else { continue };
                let notrap = self.func.dfg.insts[l].memflags_data(&self.func.dfg).is_some_and(|f| f.notrap());
                if !matches!(opcode, Opcode::Load | Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32
                    | Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32)
                    || !notrap
                {
                    continue;
                }
                let v = self.func.dfg.first_result(l);
                // In-block uses, in order.
                let mut uses: Vec<(usize, crate::ir::Inst)> = insts[k + 1..]
                    .iter()
                    .enumerate()
                    .filter(|(_, u)| self.func.dfg.inst_values(**u).any(|x| self.func.dfg.resolve_aliases(x) == v))
                    .map(|(j, &u)| (k + 1 + j, u))
                    .collect();
                uses.sort_unstable();
                let mut cur: (usize, Value) = (k, v);
                for (uk, u) in uses {
                    // The value is fresh enough, or a writer intervenes.
                    if uk - cur.0 <= dist || (last_write[uk] != usize::MAX && last_write[uk] >= k) {
                        continue;
                    }
                    let ni = self.func.dfg.clone_inst(l);
                    self.func.layout.insert_inst(ni, u);
                    let nv = self.func.dfg.first_result(ni);
                    let old = cur.1;
                    let f = &mut self.func.dfg;
                    let raw: Vec<Value> = f.inst_values(u).filter(|&x| f.resolve_aliases(x) == v || x == old).collect();
                    f.map_inst_values(u, |x| if raw.contains(&x) { nv } else { x });
                    cur = (uk, nv);
                }
            }
        }
    }

    /// PLIRON: give a loop's shared `base + index` address a copy per
    /// outside use block (`PLIRON_AMODESPLIT`, default on since 2026-11-22, `=0` off). Lowering folds
    /// `p = iadd a, b` into a load's `[a, b]` amode only when the load is
    /// its one direct use (patch 86). serde_json's escape scan loads each
    /// byte through `p = s + i` and also uses `p` on its exit and escape
    /// paths, so the loop materialized `p` every byte (`add; ldurb [p]`,
    /// LLVM `ldrb [s, i]`). When `p`'s one use in its own block is a
    /// zero-offset load or store address and its other uses sit in blocks
    /// of no deeper loop, each of those blocks gets its own `iadd`.
    fn amode_split(&mut self) {
        use crate::ir::{InstructionData, Opcode, Value};
        use crate::{FxHashMap, FxHashSet};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_AMODESPLIT").as_deref() != Ok("0")) {
            return;
        }
        fn others_dominated(
            dt: &crate::dominator_tree::DominatorTree,
            x: crate::ir::Block,
            all: &[crate::ir::Block],
        ) -> usize {
            all.iter().filter(|&&y| dt.block_dominates(x, y)).count()
        }
        let mut uses: FxHashMap<Value, Vec<(crate::ir::Inst, crate::ir::Block)>> = FxHashMap::default();
        let mut adds = vec![];
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                if let InstructionData::Binary { opcode: Opcode::Iadd, .. } = self.func.dfg.insts[i]
                    && self.func.dfg.ctrl_typevar(i) == crate::ir::types::I64
                {
                    adds.push((i, b));
                }
                for v in self.func.dfg.inst_values(i) {
                    uses.entry(self.func.dfg.resolve_aliases(v)).or_default().push((i, b));
                }
            }
        }
        if adds.is_empty() {
            return;
        }
        self.compute_loop_analysis();
        let mut cands = vec![];
        for (i, b) in adds {
            if self.loop_analysis.innermost_loop(b).is_none() {
                continue;
            }
            let v = self.func.dfg.first_result(i);
            let Some(us) = uses.get(&v) else { continue };
            let mut local = 0;
            let mut others: FxHashSet<crate::ir::Block> = FxHashSet::default();
            for &(u, ub) in us {
                if ub != b {
                    others.insert(ub);
                    continue;
                }
                let r = |x: Value| self.func.dfg.resolve_aliases(x) == v;
                local += match self.func.dfg.insts[u] {
                    InstructionData::Load { arg, offset, .. } if r(arg) && i32::from(offset) == 0 => 1,
                    InstructionData::Store { args: [x, a], offset, .. }
                        if r(a) && !r(x) && i32::from(offset) == 0 =>
                    {
                        1
                    }
                    _ => 2,
                };
            }
            let lvl = self.loop_analysis.loop_level(b).level();
            // `PLIRON_AMODESPLIT_MAX` (default 16; was 4, which kept serde_json's
            // escape scan out: its escape path uses the address in 5+ blocks).
            static MAXB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            let maxb = *MAXB.get_or_init(|| {
                std::env::var("PLIRON_AMODESPLIT_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(16)
            });
            if local != 1
                || others.is_empty()
                || others.len() > maxb
                || others.iter().any(|&ub| self.loop_analysis.loop_level(ub).level() > lvl)
            {
                continue;
            }
            cands.push((i, v, others));
        }
        for (i, v, others) in cands {
            // A use block under another one's copy reuses it: dominators
            // first, so a path through several use blocks adds once.
            let all: Vec<crate::ir::Block> = others.into_iter().collect();
            let mut others = all.clone();
            others.sort_by_key(|&x| core::cmp::Reverse(others_dominated(&self.domtree, x, &all)));
            let mut made: Vec<(crate::ir::Block, Value)> = vec![];
            for ub in others {
                let nv = match made.iter().find(|&&(c, _)| self.domtree.block_dominates(c, ub)) {
                    Some(&(_, nv)) => nv,
                    None => {
                        let ni = self.func.dfg.clone_inst(i);
                        let Some(first) = self.func.layout.first_inst(ub) else { continue };
                        self.func.layout.insert_inst(ni, first);
                        let nv = self.func.dfg.first_result(ni);
                        made.push((ub, nv));
                        nv
                    }
                };
                let insts: Vec<crate::ir::Inst> =
                    self.func.layout.block_insts(ub).filter(|&u| self.func.dfg.inst_results(u) != [nv]).collect();
                for u in insts {
                    let f = &mut self.func.dfg;
                    let raw: Vec<Value> = f.inst_values(u).filter(|&x| f.resolve_aliases(x) == v).collect();
                    if !raw.is_empty() {
                        f.map_inst_values(u, |x| if raw.contains(&x) { nv } else { x });
                    }
                }
            }
        }
    }

    /// PLIRON: live-range split for shrink-wrapping (`PLIRON_SHRINKWRAP=1`,
    /// aarch64). The save point (VCode `pliron_shrink_wrap`) can only move
    /// below the entry if no earlier block holds a value in a callee-saved
    /// register; but a value loaded early and used past a call is allocated
    /// one for its whole range (serde_json's `skip_to_escape` loaded the
    /// cursor and length into x20/x21 in its entry block). Here the likely
    /// save block `S` (the nearest common dominator of blocks with calls or
    /// stack-slot operations, outside every loop) takes each value live into
    /// its dominance region as a block parameter, so the early range ends at
    /// the edge and the callee-saved copy starts inside `S`; constants are
    /// cloned into `S` instead.
    /// PLIRON: does block `b` hold a call that some value may live across
    /// (see `shrink_split`)? A call followed only by the block's
    /// terminator, a `return` or a `jump` to a return-only block whose
    /// arguments are all results of that call, or a `trap`, is in tail
    /// position.
    fn shrink_live_call(&self, b: crate::ir::Block) -> bool {
        use crate::ir::{BlockArg, Opcode};
        let f = &self.func;
        let ret_only = |blk: crate::ir::Block| {
            let mut it = f.layout.block_insts(blk);
            matches!(it.next(), Some(t) if f.dfg.insts[t].opcode() == Opcode::Return)
        };
        let insts: Vec<crate::ir::Inst> = f.layout.block_insts(b).collect();
        for (k, &i) in insts.iter().enumerate() {
            let iop = f.dfg.insts[i].opcode();
            if !iop.is_call() {
                continue;
            }
            if matches!(iop, Opcode::ReturnCall | Opcode::ReturnCallIndirect) {
                continue;
            }
            let res: Vec<crate::ir::Value> = f.dfg.inst_results(i).to_vec();
            let from_call = |v: crate::ir::Value| res.contains(&f.dfg.resolve_aliases(v));
            let tail = match &insts[k + 1..] {
                [t] => {
                    let op = f.dfg.insts[*t].opcode();
                    if op == Opcode::Return {
                        f.dfg.inst_args(*t).iter().all(|&v| from_call(v))
                    } else if op == Opcode::Trap {
                        // A call that does not return (a panic) keeps
                        // nothing live either.
                        true
                    } else if op == Opcode::Jump {
                        f.dfg.insts[*t]
                            .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                            .iter()
                            .all(|bc| {
                                ret_only(bc.block(&f.dfg.value_lists))
                                    && bc.args(&f.dfg.value_lists).all(|a| match a {
                                        BlockArg::Value(v) => from_call(v),
                                        _ => false,
                                    })
                            })
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !tail {
                return true;
            }
        }
        false
    }

    fn shrink_split(&mut self, x64: bool) {
        use crate::ir::{BlockArg, InstBuilder, InstructionData, Opcode, Value};
        use crate::cursor::{Cursor, FuncCursor};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        crate::machinst::vcode::PLIRON_SPLIT_BLOCK.with(|c| c.set(None));
        crate::machinst::vcode::PLIRON_SPLIT_SRET.with(|c| *c.borrow_mut() = None);
        if !*ON.get_or_init(|| std::env::var("PLIRON_SHRINKWRAP").as_deref() != Ok("0")) {
            return;
        }
        // `PLIRON_SHRINKWRAP_FNS=lo..hi`: only functions whose content
        // hash (FNV-1a of the signature and the opcode sequence; the name
        // is only a `u0:N` index here) is in [lo, hi) are shrink-wrapped,
        // for bisecting; `PLIRON_SHRINKWRAP_DEBUG` prints each hash.
        static FNS: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
        let fns = *FNS.get_or_init(|| {
            let v = std::env::var("PLIRON_SHRINKWRAP_FNS").ok()?;
            let (a, b) = v.split_once("..")?;
            Some((a.parse().ok()?, b.parse().ok()?))
        });
        let name = format!("{}", self.func.name);
        let mut h = format!("{}", self.func.signature)
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3));
        if fns.is_some() || std::env::var_os("PLIRON_SHRINKWRAP_DEBUG").is_some() {
            for b in self.func.layout.blocks() {
                for i in self.func.layout.block_insts(b) {
                    h = (h ^ self.func.dfg.insts[i].opcode() as u64).wrapping_mul(0x100_0000_01b3);
                }
            }
        }
        let off = fns.is_some_and(|(lo, hi)| h < lo || h >= hi);
        crate::machinst::vcode::PLIRON_SW_OFF.with(|c| c.set(off));
        if std::env::var_os("PLIRON_SHRINKWRAP_DEBUG").is_some() {
            eprintln!("shrink_split fn {name} hash {h}{}", if off { " (off)" } else { "" });
        }
        if off {
            return;
        }
        // `PLIRON_SHRINKWRAP_MAXLIVEIN=<n>` (default 3): no split when more
        // values than this are live into S (each is a copy on S's path,
        // which is often the hot one: `RawVecInner::grow_amortized` paid
        // four `mov`s per call to skip the saves on its zero-size exit).
        // Exact counts against 16: rust-protobuf -0.38%, regex +0.32%,
        // html-rewriter +0.09%; against no shrink-wrapping every held-out
        // program is equal or better at 3 (PARITY, native item).
        static MAXLI: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let max_livein = *MAXLI.get_or_init(|| {
            std::env::var("PLIRON_SHRINKWRAP_MAXLIVEIN").ok().and_then(|v| v.parse().ok()).unwrap_or(3)
        });
        let Some(entry) = self.func.layout.entry_block() else { return };
        static SW_RETCALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let sw_retcall = *SW_RETCALL.get_or_init(|| {
            std::env::var("PLIRON_SHRINKWRAP_RETCALL").as_deref() != Ok("0")
        });
        let is_retcall = |op: Opcode| matches!(op, Opcode::ReturnCall | Opcode::ReturnCallIndirect);
        let frame_op = |op: Opcode| {
            (op.is_call() && !(sw_retcall && is_retcall(op)))
                || matches!(op, Opcode::StackAddr | Opcode::TlsValue | Opcode::DynamicStackAddr
                    | Opcode::GetFramePointer | Opcode::GetStackPointer | Opcode::GetReturnAddress)
        };
        let fblocks: Vec<crate::ir::Block> = self
            .func
            .layout
            .blocks()
            .filter(|&b| self.func.layout.block_insts(b).any(|i| frame_op(self.func.dfg.insts[i].opcode())))
            .collect();
        if fblocks.is_empty() {
            return;
        }
        // Without a call the region needs no callee-saved register for a
        // value live across one, so the split only buys moving the frame
        // allocation, and its edge copies cost more than that (serde_json's
        // `skip_to_escape`: five `mov`s per call to skip one `sub sp`;
        // rust-json +0.5% executed instructions). The save point itself is
        // still chosen after regalloc. `PLIRON_SHRINKWRAP_LEAF=1` splits
        // leaf functions too.
        //
        // Likewise when every call is in tail position (only a return, or
        // a jump to a block that only returns, follows it, passing nothing
        // but the call's results): nothing is live across such a call, so
        // no callee-saved register is needed either (`drop_glue` of a
        // `RawVec`: `if cap != 0 { dealloc(ptr, cap) }` got two copies and
        // kept its frame record at the entry).
        static LEAF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*LEAF.get_or_init(|| std::env::var("PLIRON_SHRINKWRAP_LEAF").as_deref() == Ok("1"))
            && !fblocks.iter().any(|&b| self.shrink_live_call(b))
        {
            return;
        }
        self.compute_cfg();
        self.compute_domtree();
        self.compute_loop_analysis();
        // Nearest common dominator: walk `idom` up from each block until a
        // block dominating the next one is found.
        let mut sb = fblocks[0];
        for &b in &fblocks[1..] {
            while !self.domtree.block_dominates(sb, b) {
                match self.domtree.idom(sb) {
                    Some(d) => sb = d,
                    None => return,
                }
            }
        }
        let dbg = std::env::var_os("PLIRON_SHRINKWRAP_DEBUG").is_some();
        if dbg {
            eprintln!(
                "shrink_split {}: frame blocks {:?} -> S {sb} (entry {}, in loop {})",
                self.func.name,
                fblocks,
                sb == entry,
                self.loop_analysis.innermost_loop(sb).is_some()
            );
        }
        let small_ret = |f: &crate::ir::Function, b: crate::ir::Block| {
            f.layout.last_inst(b).is_some_and(|t| {
                let op = f.dfg.insts[t].opcode();
                op.is_return() || (sw_retcall && is_retcall(op))
            }) && f.layout.block_insts(b).count() <= 4
        };
        static PREHEAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let prehead_on = *PREHEAD.get_or_init(|| {
            std::env::var("PLIRON_SHRINKWRAP_PREHEAD").as_deref() != Ok("0")
        });
        let mut created_prehead = false;
        // PLIRON (`PLIRON_SHRINKWRAP_PREHEAD`, default on, `=0` off): when the NCD `sb` of
        // frame-needing blocks is a loop header with outside non-back-edge
        // entries (e.g. `if len == 0 { return; } for x in slice { call(x); }`),
        // climbing out of the loop lands back on `entry` and forfeits
        // shrink-wrapping. Split the outside entry edges into a dedicated
        // preheader block `pre` (outside the loop) whenever `sb`'s region is
        // already closed and avoided by a warm exit.
        if prehead_on && sb != entry {
            if let Some(mut top_lp) = self.loop_analysis.innermost_loop(sb) {
                while let Some(p) = self.loop_analysis.loop_parent(top_lp) {
                    top_lp = p;
                }
                if self.loop_analysis.loop_header(top_lp) == sb {
                    let outside_preds: Vec<crate::flowgraph::BlockPredecessor> = self
                        .cfg
                        .pred_iter(sb)
                        .filter(|p| !self.loop_analysis.is_in_loop(p.block, top_lp))
                        .collect();
                    let preds_ok = !outside_preds.is_empty()
                        && outside_preds.iter().all(|p| {
                            p.block != sb
                                && matches!(
                                    self.func.dfg.insts[p.inst],
                                    InstructionData::Jump { .. } | InstructionData::Brif { .. }
                                )
                        });
                    if preds_ok {
                        // Verify `sb` is a closed region (modulo `small_ret`)
                        // and has a non-cold exit avoiding `sb` BEFORE mutating
                        // the CFG so we never leave unused preheaders behind.
                        let mut seen: crate::FxHashSet<crate::ir::Block> =
                            crate::FxHashSet::default();
                        let mut wl: Vec<crate::ir::Block> = self.cfg.succ_iter(sb).collect();
                        let mut closed = true;
                        while let Some(b) = wl.pop() {
                            if !seen.insert(b) {
                                continue;
                            }
                            if !self.domtree.block_dominates(sb, b) {
                                if small_ret(&self.func, b) {
                                    continue;
                                }
                                closed = false;
                                break;
                            }
                            wl.extend(self.cfg.succ_iter(b));
                        }
                        let is_ret = |b: crate::ir::Block| {
                            self.func.layout.last_inst(b).is_some_and(|t| {
                                let op = self.func.dfg.insts[t].opcode();
                                op.is_return() || (sw_retcall && is_retcall(op))
                            })
                        };
                        let warm_exit = closed
                            && self.func.layout.blocks().any(|b| {
                                !self.domtree.block_dominates(sb, b)
                                    && !self.func.layout.is_cold(b)
                                    && (is_ret(b)
                                        || self
                                            .cfg
                                            .succ_iter(b)
                                            .any(|s| s != sb && is_ret(s)))
                            });
                        if warm_exit {
                            let pre = self.func.dfg.make_block();
                            self.func.layout.insert_block(pre, sb);
                            let param_tys: Vec<crate::ir::Type> = self
                                .func
                                .dfg
                                .block_params(sb)
                                .iter()
                                .map(|&p| self.func.dfg.value_type(p))
                                .collect();
                            let pre_args: Vec<BlockArg> = param_tys
                                .into_iter()
                                .map(|ty| BlockArg::Value(self.func.dfg.append_block_param(pre, ty)))
                                .collect();
                            {
                                let mut pos = FuncCursor::new(&mut self.func).at_bottom(pre);
                                pos.ins().jump(sb, &pre_args);
                            }
                            for p in outside_preds {
                                let dfg = &mut self.func.dfg;
                                for bc in dfg.insts[p.inst].branch_destination_mut(
                                    &mut dfg.jump_tables,
                                    &mut dfg.exception_tables,
                                ) {
                                    if bc.block(&dfg.value_lists) == sb {
                                        bc.set_block(pre, &mut dfg.value_lists);
                                    }
                                }
                            }
                            self.compute_cfg();
                            self.compute_domtree();
                            self.compute_loop_analysis();
                            sb = pre;
                            created_prehead = true;
                            if dbg {
                                eprintln!("shrink_split: created preheader {pre} for loop header");
                            }
                        }
                    }
                }
            }
        }
        // Out of loops: the save runs once, before the outermost loop.
        while sb != entry && self.loop_analysis.innermost_loop(sb).is_some() {
            match self.domtree.idom(sb) {
                Some(d) => sb = d,
                None => return,
            }
        }
        // Closed region: every block reachable from S must be dominated by
        // S (a small return block excepted: it is duplicated below), or a
        // value used past S's region stays live across S's calls and keeps
        // its callee-saved register from the entry on (pulldown's
        // `scan_nextline`: the end pointer, used after the SIMD loop rejoins).
        let mut climbs = 0;
        loop {
            if sb == entry || climbs > 32 {
                return;
            }
            let mut seen: crate::FxHashSet<crate::ir::Block> = crate::FxHashSet::default();
            let mut wl: Vec<crate::ir::Block> = self.cfg.succ_iter(sb).collect();
            let mut closed = true;
            while let Some(b) = wl.pop() {
                if !seen.insert(b) {
                    continue;
                }
                if !self.domtree.block_dominates(sb, b) {
                    if small_ret(&self.func, b) {
                        continue;
                    }
                    closed = false;
                    break;
                }
                wl.extend(self.cfg.succ_iter(b));
            }
            if closed {
                break;
            }
            match self.domtree.idom(sb) {
                Some(d) => sb = d,
                None => return,
            }
            climbs += 1;
        }
        if dbg {
            eprintln!("shrink_split: closed save block {sb} after {climbs} climbs");
        }
        // Only an early exit that is not cold pays for the split: when every
        // way out that avoids S is a cold block (an `Err` return, a panic),
        // S runs on every warm call and its edge copies are pure cost
        // (`RawVecInner::grow_amortized`: the capacity-overflow return;
        // rust-protobuf +0.3%). The save point is still chosen after
        // regalloc. `PLIRON_SHRINKWRAP_COLD=1` splits anyway.
        static COLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*COLD.get_or_init(|| std::env::var("PLIRON_SHRINKWRAP_COLD").as_deref() == Ok("1")) {
            let f = &self.func;
            let is_ret = |b: crate::ir::Block| {
                f.layout.last_inst(b).is_some_and(|t| {
                    let op = f.dfg.insts[t].opcode();
                    op.is_return() || (sw_retcall && is_retcall(op))
                })
            };
            let warm_exit = f.layout.blocks().any(|b| {
                !self.domtree.block_dominates(sb, b)
                    && !f.layout.is_cold(b)
                    && (is_ret(b) || self.cfg.succ_iter(b).any(|s| s != sb && is_ret(s)))
            });
            if !warm_exit {
                if dbg {
                    eprintln!("shrink_split: no warm exit avoids {sb}");
                }
                return;
            }
        }
        // A small return block reached from both sides of S gets a copy for
        // the edges from outside S's region, so every return reachable
        // from S is dominated by it (VCode's shrink-wrap condition).
        let rets: Vec<crate::ir::Block> = self
            .func
            .layout
            .blocks()
            .filter(|&b| {
                !self.domtree.block_dominates(sb, b)
                    && self.func.layout.last_inst(b).is_some_and(|t| {
                        let op = self.func.dfg.insts[t].opcode();
                        op.is_return() || (sw_retcall && is_retcall(op))
                    })
                    && self.func.layout.block_insts(b).count() <= 4
            })
            .collect();
        let mut cloned = false;
        for r in rets {
            let preds: Vec<crate::flowgraph::BlockPredecessor> = self.cfg.pred_iter(r).collect();
            let (inside, outside): (Vec<crate::flowgraph::BlockPredecessor>, Vec<crate::flowgraph::BlockPredecessor>) =
                preds.iter().copied().partition(|p| self.domtree.block_dominates(sb, p.block));
            if inside.is_empty()
                || outside.is_empty()
                || outside.iter().any(|p| !matches!(self.func.dfg.insts[p.inst], InstructionData::Jump { .. } | InstructionData::Brif { .. }))
            {
                continue;
            }
            let nr = self.func.dfg.make_block();
            self.func.layout.insert_block_after(nr, r);
            let mut vmap: crate::FxHashMap<Value, Value> = crate::FxHashMap::default();
            for &p in self.func.dfg.block_params(r).to_vec().iter() {
                let ty = self.func.dfg.value_type(p);
                let np = self.func.dfg.append_block_param(nr, ty);
                vmap.insert(p, np);
            }
            for i in self.func.layout.block_insts(r).collect::<Vec<_>>() {
                let ni = self.func.dfg.clone_inst(i);
                for (o, n) in self.func.dfg.inst_results(i).to_vec().into_iter().zip(self.func.dfg.inst_results(ni).to_vec()) {
                    vmap.insert(o, n);
                }
                let m = vmap.clone();
                self.func.dfg.map_inst_values(ni, |v| m.get(&v).copied().unwrap_or(v));
                self.func.layout.append_inst(ni, nr);
            }
            for p in outside {
                let dfg = &mut self.func.dfg;
                for bc in dfg.insts[p.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                    if bc.block(&dfg.value_lists) == r {
                        bc.set_block(nr, &mut dfg.value_lists);
                    }
                }
            }
            cloned = true;
        }
        if cloned {
            self.compute_cfg();
            self.compute_domtree();
            self.compute_loop_analysis();
        }

        // Every edge into S must be a plain jump or brif (args appendable).
        let preds: Vec<crate::ir::Inst> = self.cfg.pred_iter(sb).map(|p| p.inst).collect();
        if preds.is_empty()
            || preds.iter().any(|&i| !matches!(self.func.dfg.insts[i], InstructionData::Jump { .. } | InstructionData::Brif { .. }))
        {
            return;
        }
        let region: Vec<crate::ir::Block> =
            self.func.layout.blocks().filter(|&b| self.domtree.block_dominates(sb, b)).collect();
        let in_region = |f: &crate::ir::Function, dt: &crate::dominator_tree::DominatorTree, v: Value| -> bool {
            match f.dfg.value_def(v) {
                crate::ir::ValueDef::Result(i, _) => f.layout.inst_block(i).is_some_and(|b| dt.block_dominates(sb, b)),
                crate::ir::ValueDef::Param(b, _) => dt.block_dominates(sb, b),
                _ => true,
            }
        };
        let mut liveins: Vec<Value> = Vec::new();
        for &b in &region {
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    if !in_region(&self.func, &self.domtree, v) && !liveins.contains(&v) {
                        liveins.push(v);
                    }
                }
            }
        }
        // PLIRON (`PLIRON_SW_SRET`, default on for an x86-64 build, `=0`
        // off): the struct-return
        // parameter is one more live-in when the region returns. x86-64
        // hands the pointer back in `%rax`, and lowering read it at every
        // `return` from the parameter's own register, so the parameter was
        // live across the region's calls whatever this split did: it took a
        // callee-saved register at the entry and the saves stayed there
        // (proc_macro2's `token_stream::IntoIter::next`: five pushes and a
        // frame on the path that only copies a token). With the copy the
        // region's returns read `S`'s parameter (`PLIRON_SPLIT_SRET`).
        static SW_SRET: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        let sret = (x64 && crate::pliron_x64_knob(&SW_SRET, "PLIRON_SW_SRET")).then(|| {
            let f = &self.func;
            let i = f.signature.special_param_index(crate::ir::ArgumentPurpose::StructReturn)?;
            let returns = region
                .iter()
                .any(|&b| f.layout.last_inst(b).is_some_and(|t| f.dfg.insts[t].opcode() == Opcode::Return));
            returns.then(|| f.dfg.block_params(entry)[i])
        })
        .flatten();
        if let Some(sv) = sret {
            if !liveins.contains(&sv) {
                liveins.push(sv);
            }
        }
        if dbg {
            eprintln!("shrink_split: {} live-ins into {sb}", liveins.len());
        }
        let is_konst = |v: Value| match self.func.dfg.value_def(v) {
            crate::ir::ValueDef::Result(i, _) => matches!(
                self.func.dfg.insts[i].opcode(),
                Opcode::Iconst | Opcode::F32const | Opcode::F64const
            ),
            _ => false,
        };
        let eff_liveins = if prehead_on {
            liveins.iter().filter(|&&v| !is_konst(v)).count()
        } else {
            liveins.len()
        };
        if (liveins.is_empty() && !created_prehead) || eff_liveins > max_livein {
            return;
        }
        crate::machinst::vcode::PLIRON_SPLIT_BLOCK.with(|c| c.set(Some(sb)));
        let mut map: crate::FxHashMap<Value, Value> = crate::FxHashMap::default();
        for &v in &liveins {
            let konst = match self.func.dfg.value_def(v) {
                crate::ir::ValueDef::Result(i, _) => matches!(
                    self.func.dfg.insts[i].opcode(),
                    Opcode::Iconst | Opcode::F32const | Opcode::F64const
                ).then_some(i),
                _ => None,
            };
            let nv = match konst {
                Some(i) => {
                    let data = self.func.dfg.insts[i];
                    let ni = self.func.dfg.make_inst(data);
                    let ctv = self.func.dfg.ctrl_typevar(i);
                    self.func.dfg.make_inst_results(ni, ctv);
                    let mut pos = FuncCursor::new(&mut self.func).at_top(sb);
                    pos.next_inst();
                    match pos.current_inst() {
                        Some(first) => pos.func.layout.insert_inst(ni, first),
                        None => pos.func.layout.append_inst(ni, sb),
                    }
                    let _ = pos.ins();
                    self.func.dfg.first_result(ni)
                }
                None => {
                    let ty = self.func.dfg.value_type(v);
                    let p = self.func.dfg.append_block_param(sb, ty);
                    for &bi in &preds {
                        let dfg = &mut self.func.dfg;
                        for bc in dfg.insts[bi].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                            if bc.block(&dfg.value_lists) == sb {
                                bc.append_argument(BlockArg::Value(v), &mut dfg.value_lists);
                            }
                        }
                    }
                    p
                }
            };
            map.insert(v, nv);
        }
        if let Some(&copy) = sret.and_then(|sv| map.get(&sv)) {
            let blocks: crate::FxHashSet<crate::ir::Block> = region.iter().copied().collect();
            crate::machinst::vcode::PLIRON_SPLIT_SRET.with(|c| *c.borrow_mut() = Some((copy, blocks)));
        }
        for &b in &region {
            for i in self.func.layout.block_insts(b).collect::<Vec<_>>() {
                let f = &mut self.func.dfg;
                let hits = f.inst_values(i).any(|v| map.contains_key(&f.resolve_aliases(v)));
                if hits {
                    let m = map.clone();
                    let resolved: Vec<(Value, Value)> =
                        f.inst_values(i).map(|v| (v, f.resolve_aliases(v))).collect();
                    let rmap: crate::FxHashMap<Value, Value> =
                        resolved.into_iter().filter_map(|(v, r)| m.get(&r).map(|&n| (v, n))).collect();
                    f.map_inst_values(i, |v| rmap.get(&v).copied().unwrap_or(v));
                }
            }
        }
    }

    fn remat_sink(&mut self, x64: bool) {
        use crate::ir::{Inst, InstructionData, Opcode, Value};
        use crate::{FxHashMap, FxHashSet};

        // `Some(on)` forced by `PLIRON_REMATSINK=0|1`, `None` = by target.
        static MODE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        static REMATSINK_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| match std::env::var("PLIRON_REMATSINK").as_deref() {
            Ok("0") => Some(false),
            Ok("1") => Some(true),
            _ => None,
        });
        if !mode.unwrap_or(x64) {
            return;
        }

        // remat inst -> set of use blocks (other than its def block).
        let mut uses: FxHashMap<Inst, FxHashSet<crate::ir::Block>> = FxHashMap::default();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                for v in self.func.dfg.inst_values(i) {
                    let v = self.func.dfg.resolve_aliases(v);
                    let Some(d) = self.func.dfg.value_def(v).inst() else {
                        continue;
                    };
                    if self.func.layout.inst_block(d) == Some(b) {
                        continue;
                    }
                    if !matches!(
                        self.func.dfg.insts[d],
                        InstructionData::UnaryGlobalValue {
                            opcode: Opcode::TlsValue
                                | Opcode::SymbolValue
                                | Opcode::FuncAddr,
                            ..
                        }
                    ) {
                        continue;
                    }
                    uses.entry(d).or_default().insert(b);
                }
            }
        }
        // Skip the (re)compute unless a remat addr crosses a block.
        if uses.is_empty() {
            return;
        }
        self.compute_loop_analysis();
        let mut n = 0;
        for (d, bs) in uses {
            let Some(db) = self.func.layout.inst_block(d) else {
                continue;
            };
            let old = self.func.dfg.resolve_aliases(self.func.dfg.first_result(d));
            for &b in &bs {
                // Only sink across a loop boundary: the use's innermost
                // loop must not contain the def.
                let Some(lp) = self.loop_analysis.innermost_loop(b) else {
                    continue;
                };
                if self.loop_analysis.is_in_loop(db, lp) {
                    continue;
                }
                let data = self.func.dfg.insts[d];
                let ni = self.func.dfg.make_inst(data);
                let ctv = self.func.dfg.ctrl_typevar(d);
                self.func.dfg.make_inst_results(ni, ctv);
                match self.func.layout.first_inst(b) {
                    Some(first) => self.func.layout.insert_inst(ni, first),
                    None => self.func.layout.append_inst(ni, b),
                }
                let nv = self.func.dfg.first_result(ni);
                let mut raw: FxHashSet<Value> = FxHashSet::default();
                for i in self.func.layout.block_insts(b) {
                    for v in self.func.dfg.inst_values(i) {
                        if self.func.dfg.resolve_aliases(v) == old {
                            raw.insert(v);
                        }
                    }
                }
                for i in self.func.layout.block_insts(b).collect::<Vec<_>>() {
                    self.func
                        .dfg
                        .map_inst_values(i, |v| if raw.contains(&v) { nv } else { v });
                }
                n += 1;
            }
            // Uses left on `old` (def block, or non-qualifying use
            // blocks) keep the original alive; otherwise drop it.
            let mut still_used = false;
            'outer: for b in self.func.layout.blocks() {
                for i in self.func.layout.block_insts(b) {
                    if self
                        .func
                        .dfg
                        .inst_values(i)
                        .any(|v| self.func.dfg.resolve_aliases(v) == old)
                    {
                        still_used = true;
                        break 'outer;
                    }
                }
            }
            if !still_used {
                self.func.layout.remove_inst(d);
                self.func.dfg.clear_results(d);
            }
        }
        if n > 0
            && *REMATSINK_DEBUG
                .get_or_init(|| std::env::var_os("PLIRON_REMATSINK_DEBUG").is_some())
        {
            eprintln!("rematsink {}: sunk {}", self.func.name, n);
        }
    }

    /// Emit `iconst k; <rop> qres, ck` at the top of `x` (or before
    /// `after` when set) and return the subtraction's result — the
    /// pre-bump value of a cursor param, rematerialized so the cursor
    /// itself can die at its memory op.
    /// PLIRON (`PLIRON_BUMPHOIST_ADD`): rewrite `u = iadd(p, c)` / `isub(p, c)`
    /// directly in terms of `qres` (`p = qres + delta_p`), avoiding a
    /// materialized `qres - k` intermediate. Returns `true` when `u` no longer
    /// reads `p`.
    fn bump_try_fold_add(
        &mut self,
        u: crate::ir::Inst,
        raw_set: &crate::FxHashSet<crate::ir::Value>,
        qres: crate::ir::Value,
        delta_p: i64,
        ty: crate::ir::Type,
        aliased: &mut bool,
    ) -> bool {
        use crate::ir::{InstructionData, Opcode};
        let InstructionData::Binary {
            opcode: op @ (Opcode::Iadd | Opcode::Isub),
            args,
        } = self.func.dfg.insts[u]
        else {
            return false;
        };
        if self.func.dfg.value_type(self.func.dfg.first_result(u)) != ty {
            return false;
        }
        let side = if raw_set.contains(&args[0]) {
            0usize
        } else if op == Opcode::Iadd && raw_set.contains(&args[1]) {
            1usize
        } else {
            return false;
        };
        let other = args[1 - side];
        if raw_set.contains(&other) {
            return false;
        }
        let other_r = self.func.dfg.resolve_aliases(other);
        let Some(c) = self.func.dfg.value_def(other_r).inst().and_then(|ci| {
            match self.func.dfg.insts[ci] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            }
        }) else {
            return false;
        };
        let bits = ty.bits();
        let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let delta = if op == Opcode::Iadd {
            delta_p.wrapping_add(c)
        } else {
            delta_p.wrapping_sub(c)
        };
        let delta_u = (delta as u64) & mask;
        if delta_u == 0 {
            let ures = self.func.dfg.first_result(u);
            self.func.layout.remove_inst(u);
            self.func.dfg.detach_inst_results(u);
            self.func.dfg.change_to_alias(ures, qres);
            *aliased = true;
            return true;
        }
        let sh = 64 - bits;
        let sdelta = ((delta_u << sh) as i64) >> sh;
        let (new_op, imm) = if sdelta < 0 && sdelta != i64::MIN {
            (Opcode::Isub, ((sdelta.wrapping_neg() as u64) & mask) as i64)
        } else {
            (Opcode::Iadd, delta_u as i64)
        };
        let ck = self.func.dfg.make_inst(InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm: imm.into(),
        });
        self.func.dfg.make_inst_results(ck, ty);
        let ckv = self.func.dfg.first_result(ck);
        self.func.layout.insert_inst(ck, u);
        self.func.dfg.insts[u] = InstructionData::Binary {
            opcode: new_op,
            args: [qres, ckv],
        };
        true
    }

    fn bump_remat(
        &mut self,
        x: crate::ir::Block,
        after: Option<crate::ir::Inst>,
        qres: crate::ir::Value,
        k: i64,
        rop: crate::ir::Opcode,
        ty: crate::ir::Type,
    ) -> crate::ir::Value {
        use crate::ir::{InstructionData, Opcode};
        let ck = self.func.dfg.make_inst(InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm: k.into(),
        });
        self.func.dfg.make_inst_results(ck, ty);
        let ckv = self.func.dfg.first_result(ck);
        let ploc = self.func.dfg.make_inst(InstructionData::Binary {
            opcode: rop,
            args: [qres, ckv],
        });
        self.func.dfg.make_inst_results(ploc, ty);
        match after {
            Some(nx) => {
                self.func.layout.insert_inst(ck, nx);
                self.func.layout.insert_inst(ploc, nx);
            }
            None => match self.func.layout.first_inst(x) {
                Some(fi) => {
                    self.func.layout.insert_inst(ck, fi);
                    self.func.layout.insert_inst(ploc, fi);
                }
                None => {
                    self.func.layout.append_inst(ck, x);
                    self.func.layout.append_inst(ploc, x);
                }
            },
        }
        self.func.dfg.first_result(ploc)
    }

    /// Perform function call inlining.
    ///
    /// Returns `true` if any function call was inlined, `false` otherwise.
    pub fn inline(&mut self, inliner: impl Inline) -> CodegenResult<bool> {
        do_inlining(&mut self.func, inliner)
    }

    /// Compile the function,
    ///
    /// Run the function through all the passes necessary to generate
    /// code for the target ISA represented by `isa`. The generated
    /// machine code is not relocated. Instead, any relocations can be
    /// obtained from `compiled_code.buffer.relocs()`.
    ///
    /// Performs any optimizations that are enabled, unless
    /// `optimize()` was already invoked.
    ///
    /// Returns the generated machine code as well as information about
    /// the function's code and read-only data.
    pub fn compile(
        &mut self,
        isa: &dyn TargetIsa,
        ctrl_plane: &mut ControlPlane,
    ) -> CompileResult<'_, &CompiledCode> {
        let stencil = self
            .compile_stencil(isa, ctrl_plane)
            .map_err(|error| CompileError {
                inner: error,
                func: &self.func,
            })?;
        Ok(self
            .compiled_code
            .insert(stencil.apply_params(&self.func.params)))
    }

    /// If available, return information about the code layout in the
    /// final machine code: the offsets (in bytes) of each basic-block
    /// start, and all basic-block edges.
    #[deprecated = "use CompiledCode::get_code_bb_layout"]
    pub fn get_code_bb_layout(&self) -> Option<(Vec<usize>, Vec<(usize, usize)>)> {
        self.compiled_code().map(CompiledCode::get_code_bb_layout)
    }

    /// Creates unwind information for the function.
    ///
    /// Returns `None` if the function has no unwind information.
    #[cfg(feature = "unwind")]
    #[deprecated = "use CompiledCode::create_unwind_info"]
    pub fn create_unwind_info(
        &self,
        isa: &dyn TargetIsa,
    ) -> CodegenResult<Option<crate::isa::unwind::UnwindInfo>> {
        self.compiled_code().unwrap().create_unwind_info(isa)
    }

    /// Run the verifier on the function.
    ///
    /// Also check that the dominator tree and control flow graph are consistent with the function.
    ///
    /// TODO: rename to "CLIF validate" or similar.
    pub fn verify<'a, FOI: Into<FlagsOrIsa<'a>>>(&self, fisa: FOI) -> VerifierResult<()> {
        let mut errors = VerifierErrors::default();
        let _ = verify_context(&self.func, &self.cfg, &self.domtree, fisa, &mut errors);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Run the verifier only if the `enable_verifier` setting is true.
    pub fn verify_if<'a, FOI: Into<FlagsOrIsa<'a>>>(&self, fisa: FOI) -> CodegenResult<()> {
        let fisa = fisa.into();
        if fisa.flags.enable_verifier() {
            self.verify(fisa)?;
        }
        Ok(())
    }

    /// Perform constant-phi removal on the function.
    pub fn remove_constant_phis<'a, FOI: Into<FlagsOrIsa<'a>>>(
        &mut self,
        fisa: FOI,
    ) -> CodegenResult<()> {
        do_remove_constant_phis(&mut self.func, &mut self.domtree);
        self.verify_if(fisa)?;
        Ok(())
    }

    /// Perform NaN canonicalizing rewrites on the function.
    pub fn canonicalize_nans(&mut self, isa: &dyn TargetIsa) -> CodegenResult<()> {
        // Currently only RiscV64 is the only arch that may not have vector support.
        let has_vector_support = match isa.triple().architecture {
            Architecture::Riscv64(_) => match isa.isa_flags().iter().find(|f| f.name == "has_v") {
                Some(value) => value.as_bool().unwrap_or(false),
                None => false,
            },
            _ => true,
        };
        do_nan_canonicalization(&mut self.func, has_vector_support);
        self.verify_if(isa)
    }

    /// Compute the control flow graph.
    pub fn compute_cfg(&mut self) {
        self.cfg.compute(&self.func)
    }

    /// Compute dominator tree.
    pub fn compute_domtree(&mut self) {
        self.domtree.compute(&self.func, &self.cfg);
    }

    /// Compute the loop analysis.
    pub fn compute_loop_analysis(&mut self) {
        self.loop_analysis
            .compute(&self.func, &self.cfg, &self.domtree)
    }

    /// Compute the control flow graph and dominator tree.
    pub fn flowgraph(&mut self) {
        self.compute_cfg();
        self.compute_domtree()
    }

    /// Perform unreachable code elimination.
    pub fn eliminate_unreachable_code<'a, FOI>(&mut self, fisa: FOI) -> CodegenResult<()>
    where
        FOI: Into<FlagsOrIsa<'a>>,
    {
        let domtree = &self.domtree;
        eliminate_unreachable_code(&mut self.func, &mut self.cfg, |block| {
            domtree.is_reachable(block)
        });
        self.verify_if(fisa)
    }

    /// Replace all redundant loads with the known values in
    /// memory. These are loads whose values were already loaded by
    /// other loads earlier, as well as loads whose values were stored
    /// by a store instruction to the same instruction (so-called
    /// "store-to-load forwarding").
    pub fn replace_redundant_loads(&mut self) -> CodegenResult<()> {
        let mut analysis = AliasAnalysis::new(&self.func, &self.domtree);
        analysis.compute_and_update_aliases(&mut self.func, &self.cfg);
        Ok(())
    }

    /// Harvest candidate left-hand sides for superoptimization with Souper.
    #[cfg(feature = "souper-harvest")]
    pub fn souper_harvest(
        &mut self,
        out: &mut std::sync::mpsc::Sender<String>,
    ) -> CodegenResult<()> {
        do_souper_harvest(&self.func, out);
        Ok(())
    }

    /// PLIRON: the egraph's ISLE prelude computes masks/min/max as u64
    /// (`ty_smin`, `ty_smax`, `ty_mask`, `ty_lane_mask` all `expect`
    /// ≤64), so a >64-bit scalar or >64-lane vector anywhere in the
    /// function panics the whole pass. rustc emits i128 routinely.
    pub fn egraph_safe(&self) -> bool {
        // PLIRON (`PLIRON_EGSAFE_I128`, default on since 2026-12-22, `=0`
        // off; `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §12): a
        // scalar `i128` does not
        // count as wide. The upstream rules that compute a type's mask or
        // bounds are guarded `fits_in_64`, and `iconst_u`/`iconst_s` build an
        // `i128` constant by extension (rules tagged `i128`).
        static I128: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let i128_ok = *I128.get_or_init(|| std::env::var("PLIRON_EGSAFE_I128").as_deref() != Ok("0"));
        let ok = |v: crate::ir::Value| {
            let ty = self.func.dfg.value_type(v);
            ((ty.is_vector() || ty.bits() <= 64) && ty.lane_count() <= 64)
                || (i128_ok && ty == crate::ir::types::I128)
        };
        if self.func.dfg.values().all(ok) {
            return true;
        }
        // PLIRON (`PLIRON_EGSAFE_LIVE`, default on for x86-64 since
        // 2026-12-14 and AArch64 since 2026-12-20, `=0` off, `=1` on
        // anywhere): the value table keeps the
        // results of instructions that left the layout. A function whose
        // `i128` multiply `wide128` split into word halves still has the old
        // `i128` values there, failed the test above, and went without any
        // egraph step, the pipeline's and the compile path's (every caller
        // of foldhash: hashbrown's probe loops kept duplicate `bitcast`s and
        // constants no GVN had seen). The egraph visits block parameters and
        // the instructions of the layout only, so only those count.
        static LIVE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_native_knob(&LIVE, "PLIRON_EGSAFE_LIVE") {
            return false;
        }
        self.func.layout.blocks().all(|b| {
            self.func.dfg.block_params(b).iter().all(|&v| ok(v))
                && self.func.layout.block_insts(b).all(|i| {
                    self.func.dfg.inst_results(i).iter().all(|&v| ok(v))
                        && self.func.dfg.inst_values(i).all(|v| ok(self.func.dfg.resolve_aliases(v)))
                })
        })
    }

    /// PLIRON (`PLIRON_EGSAFE_DEBUG=1`, reporting only): one `egsafe:` line on
    /// stderr for each function the compile path's egraph skips, with its
    /// symbol, how many wide values its layout holds and the first of them.
    fn egsafe_debug(&self) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("PLIRON_EGSAFE_DEBUG").is_some()) {
            return;
        }
        let wide = |v: crate::ir::Value| {
            let ty = self.func.dfg.value_type(v);
            !((ty.is_vector() || ty.bits() <= 64) && ty.lane_count() <= 64)
        };
        let (mut n, mut first) = (0usize, None);
        for b in self.func.layout.blocks() {
            for &v in self.func.dfg.block_params(b) {
                if wide(v) {
                    n += 1;
                    first.get_or_insert((v, None));
                }
            }
            for i in self.func.layout.block_insts(b) {
                for &v in self.func.dfg.inst_results(i) {
                    if wide(v) {
                        n += 1;
                        first.get_or_insert((v, Some(self.func.dfg.insts[i].opcode())));
                    }
                }
            }
        }
        let what = match first {
            Some((v, Some(op))) => std::format!("{v}: {} = {op}", self.func.dfg.value_type(v)),
            Some((v, None)) => std::format!("{v}: {} block parameter", self.func.dfg.value_type(v)),
            None => "none (only values outside the layout)".into(),
        };
        crate::PLIRON_FN_NAME.with(|name| {
            std::eprintln!(
                "egsafe: {} insts {} wide {n} first {what}",
                name.borrow(),
                self.func.dfg.num_insts()
            );
        });
    }

    /// Run optimizations via the egraph infrastructure.
    pub fn egraph_pass<'a, FOI>(
        &mut self,
        fisa: FOI,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<()>
    where
        FOI: Into<FlagsOrIsa<'a>>,
    {
        static STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let _tt = timing::egraph();

        trace!(
            "About to optimize with egraph phase:\n{}",
            self.func.display()
        );
        let fisa = fisa.into();
        self.compute_loop_analysis();
        let mut alias_analysis = AliasAnalysis::new(&self.func, &self.domtree);
        let mut pass = EgraphPass::new(
            &mut self.func,
            &self.domtree,
            &self.loop_analysis,
            &mut alias_analysis,
            ctrl_plane,
            &mut self.cfg,
        );
        let cfg_maybe_changed = pass.run();
        let renames = core::mem::take(&mut pass.stats.renames);
        let mut egraph_effects = 0u32;
        if cfg_maybe_changed {
            egraph_effects |= Self::EGRAPH_EFF_CFG;
        }
        if pass.stats.alias_analysis_removed_load > 0
            || pass.stats.alias_analysis_removed_idempotent_store > 0
            || pass.stats.alias_analysis_removed_dead_store > 0
        {
            egraph_effects |= Self::EGRAPH_EFF_MEM;
        }
        if pass.stats.skeleton_inst_simplified > 0 || pass.stats.skeleton_inst_gvn > 0 {
            egraph_effects |= Self::EGRAPH_EFF_SKEL;
        }
        if !renames.is_empty()
            || pass.stats.pure_inst_deduped > 0
            || pass.stats.pure_inst_subsume > 0
            || pass.stats.pure_inst_insert_new > 0
            || pass.stats.union > 0
            || pass.stats.subsume > 0
            || pass.stats.elaborate_remat > 0
            || pass.stats.elaborate_licm_hoist > 0
            || pass.stats.elaborate_func_pre_insts != pass.stats.elaborate_func_post_insts
        {
            egraph_effects |= Self::EGRAPH_EFF_PURE;
        }
        log::debug!("egraph stats: {:?}", pass.stats);
        if *STATS.get_or_init(|| std::env::var_os("PLIRON_STATS").is_some()) {
            let stats = pass.stats.clone();
            drop(pass);
            eprintln!("egraph stats {:?}: {:?}", self.func.name, stats);
        }
        self.egraph_renames = renames;
        self.egraph_effects = egraph_effects;
        self.egraph_changed = egraph_effects != 0;
        trace!("After egraph optimization:\n{}", self.func.display());

        // PLIRON: `run` recomputes `cfg` when it rewrites a terminator
        // and its unreachable-block sweep maintains it — the graph is
        // always valid here. `domtree` is stale only in that case:
        // pure-node rewrites keep dominance intact.
        if cfg_maybe_changed {
            self.compute_domtree();
        }

        self.verify_if(fisa)?;

        Ok(())
    }
}

/// PLIRON (`PLIRON_BUMPHOIST_CURSOR`, opt-in): see `bump_cursor_steps`.
fn bump_cursor_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_BUMPHOIST_CURSOR").as_deref() == Ok("1"))
}
