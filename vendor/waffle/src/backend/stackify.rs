//! Stackify implementation to produce structured control flow from an
//! arbitrary CFG.
//!
//! See the paper
//!
//! - Norman Ramsey. Beyond Relooper: recursive translation of
//!   unstructured control flow to structured control flow. In ICFP
//!   2022 (Functional Pearl). https://dl.acm.org/doi/10.1145/3547621
//!
//! for more details on how this algorithm works.

use crate::backend::bitset::Bitset;
use crate::backend::localify::Localifier;
use crate::backend::treeify::Trees;
use crate::cfg::CFGInfo;
use crate::entity::EntityRef;
use crate::ir::{Block, BlockTarget, FunctionBody, Terminator, Type, Value, ValueDef};
use crate::Operator;
use fxhash::FxHashSet as HashSet;
use std::convert::TryFrom;

#[derive(Clone, Debug)]
pub enum WasmBlock<'a> {
    /// A Wasm block that has the given contents and whose label jumps
    /// to the given CFG block exit.
    Block {
        body: Vec<WasmBlock<'a>>,
        out: Block,
    },
    /// A Wasm loop that has the given contents and whose label jumps
    /// to the given CFG block header.
    Loop {
        body: Vec<WasmBlock<'a>>,
        header: Block,
    },
    /// A leaf node: one CFG block.
    Leaf { block: Block },
    /// A translated unconditional branch.
    Br { target: WasmLabel },
    /// PLIRON: conditional branch (`br_if`), used when rewriting
    /// `If` into the LLVM-style `block`+`br_if` shape.
    BrIf { cond: Value, target: WasmLabel },
    /// PLIRON (`PLIRON_WBACKBRIF`, default on): a loop latch's back edge as one
    /// conditional branch, LLVM's shape: `cond` (negated when the back
    /// edge is the false side), the header-parameter transfer, then
    /// `br_if target`. The transfer runs on the exit path too, so it is
    /// only formed when the locals it writes are dead there.
    BrIfMoves {
        cond: Value,
        negate: bool,
        from: &'a [Value],
        to: &'a [(Type, Value)],
        target: WasmLabel,
    },
    /// A translated conditional. `results`, when set, is the merge
    /// param list both arms produce on the operand stack instead of
    /// via `BlockParams`+`local.set` (LLVM's typed-`if` shape).
    If {
        cond: Value,
        if_true: Vec<WasmBlock<'a>>,
        if_false: Vec<WasmBlock<'a>>,
        results: Option<&'a [(Type, Value)]>,
    },
    /// A translated select (switch).
    Select {
        selector: Value,
        targets: Vec<WasmLabel>,
        default: WasmLabel,
    },
    /// Blockparam transfer.
    BlockParams {
        from: &'a [Value],
        to: &'a [(Type, Value)],
    },
    /// PLIRON: same-join CondBr — for each param, `select` between the
    /// true/false edge args then `local.set`, instead of an `if`/`else`
    /// with BlockParams in each arm. Matches LLVM's diamond shape.
    SelectJoin {
        cond: Value,
        if_true: &'a [Value],
        if_false: &'a [Value],
        to: &'a [(Type, Value)],
    },
    /// A function return instruction.
    Return { values: &'a [Value] },
    /// An unreachable instruction.
    Unreachable,
}

/// Note that we need to drop iteratively, avoiding recursion in the
/// default derived impl, to avoid blowing the stack (the tree can get
/// very deep).
impl<'a> Drop for WasmBlock<'a> {
    fn drop(&mut self) {
        fn children<'a>(b: &mut WasmBlock<'a>, out: &mut Vec<WasmBlock<'a>>) {
            match b {
                WasmBlock::Block { body, .. } | WasmBlock::Loop { body, .. } => {
                    out.append(body);
                }
                WasmBlock::If {
                    if_true,
                    if_false,
                    ..
                } => {
                    out.append(if_true);
                    out.append(if_false);
                }
                _ => {}
            }
        }
        let mut work = vec![];
        children(self, &mut work);
        while let Some(mut b) = work.pop() {
            children(&mut b, &mut work);
        }
    }
}

/// A Wasm branch target label: number of scopes outward to branch to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmLabel(u32);
impl WasmLabel {
    fn new(i: usize) -> WasmLabel {
        WasmLabel(u32::try_from(i).unwrap())
    }
    fn add(&self, extra: usize) -> WasmLabel {
        WasmLabel(self.0.checked_add(u32::try_from(extra).unwrap()).unwrap())
    }
    pub fn index(&self) -> u32 {
        self.0
    }
}

pub struct Context<'a, 'b> {
    body: &'a FunctionBody,
    cfg: &'b CFGInfo,
    merge_nodes: HashSet<Block>,
    loop_headers: HashSet<Block>,
    ctrl_stack: Vec<CtrlEntry>,
    // Explicit recursion:
    // - Stack of actions/continuations.
    process_stack: Vec<StackEntry<'a>>,
    // - Stack of result/body vectors.
    result: Vec<Vec<WasmBlock<'a>>>,
    // - Stack of merge-node-children lists.
    merge_node_children: Vec<Vec<Block>>,
    /// PLIRON: `PLIRON_WASM_BRTAB_SHARE=1`, read once per function.
    brtab_share: bool,
}

#[derive(Clone, Copy, Debug)]
enum CtrlEntry {
    Block { out: Block },
    Loop { header: Block },
    IfThenElse,
}

impl CtrlEntry {
    fn label(&self) -> Block {
        match self {
            CtrlEntry::Block { out } => *out,
            CtrlEntry::Loop { header } => *header,
            CtrlEntry::IfThenElse => Block::invalid(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum StackEntry<'a> {
    DomSubtree(Block),
    EndDomSubtree,
    NodeWithin(Block, usize),
    FinishLoop(Block),
    FinishBlock(Block),
    Else,
    FinishIf(Value),
    DoBranch(Block, &'a BlockTarget),
}

impl<'a, 'b> Context<'a, 'b> {
    pub fn new(body: &'a FunctionBody, cfg: &'b CFGInfo) -> anyhow::Result<Self> {
        let (merge_nodes, loop_headers) = Self::compute_merge_nodes_and_loop_headers(body, cfg)?;
        Ok(Self {
            body,
            cfg,
            merge_nodes,
            loop_headers,
            ctrl_stack: vec![],
            process_stack: vec![],
            result: vec![],
            merge_node_children: vec![],
            // PLIRON: default on since 2026-11-17 (`=0` off).
            brtab_share: !std::env::var_os("PLIRON_WASM_BRTAB_SHARE").is_some_and(|v| v == "0"),
        })
    }

    fn compute_merge_nodes_and_loop_headers(
        body: &FunctionBody,
        cfg: &CFGInfo,
    ) -> anyhow::Result<(HashSet<Block>, HashSet<Block>)> {
        let mut loop_headers = HashSet::default();
        let mut branched_once = HashSet::default();
        let mut merge_nodes = HashSet::default();

        for (block_rpo, &block) in cfg.rpo.entries() {
            for &succ in &body.blocks[block].succs {
                log::trace!(
                    "block {} ({}) rpo {} has succ {} ({})",
                    block,
                    body.blocks[block].desc,
                    block_rpo,
                    succ,
                    body.blocks[succ].desc,
                );
                let succ_rpo = cfg.rpo_pos[succ].unwrap();
                log::trace!(" -> succ rpo {}", succ_rpo);
                if succ_rpo <= block_rpo {
                    if !cfg.dominates(succ, block) {
                        anyhow::bail!(
                            "Irreducible control flow: edge from {} ({}) to {} ({})",
                            block,
                            body.blocks[block].desc,
                            succ,
                            body.blocks[succ].desc
                        );
                    }
                    // Backward branch.
                    loop_headers.insert(succ);
                } else {
                    // Forward branch.
                    if !branched_once.insert(succ) {
                        merge_nodes.insert(succ);
                    }
                }
            }
        }

        // Make any `select` target a "merge node" too, so it gets its
        // own block.
        for &block in cfg.rpo.values() {
            if let &Terminator::Select {
                ref targets,
                ref default,
                ..
            } = &body.blocks[block].terminator
            {
                for target in &targets[..] {
                    merge_nodes.insert(target.block);
                }
                merge_nodes.insert(default.block);
            }
        }

        // PLIRON: cold / short CondBr error tails as merges so a hot
        // `br_if`/`if` edge carries no BlockParams (moves sit in the
        // cold region). `PLIRON_WASM_COLDBR=1` (default off).
        if std::env::var_os("PLIRON_WASM_COLDBR").is_some_and(|v| v == "1") {
            for &b in &body.cold {
                if b != body.entry {
                    merge_nodes.insert(b);
                }
            }
            for b in trivial_cold_tails(body) {
                merge_nodes.insert(b);
            }
        }

        Ok((merge_nodes, loop_headers))
    }

    pub fn compute(self) -> Vec<WasmBlock<'a>> {
        self.compute_with(None)
    }

    /// `compute`, plus the back-edge `br_if` rewrite (`close_back_edges`)
    /// when `locals` carries per-block live-in locals.
    pub fn compute_with(mut self, locals: Option<(&Localifier, &Trees)>) -> Vec<WasmBlock<'a>> {
        self.result.push(vec![]);
        self.process_stack
            .push(StackEntry::DomSubtree(self.cfg.entry));
        while let Some(top) = self.process_stack.pop() {
            self.process(top);
        }
        let mut out = self.result.pop().unwrap();
        if let Some((locals, trees)) = locals {
            let cx = BackCx {
                body: self.body,
                locals,
                trees,
            };
            let n = close_back_edges(&cx, &mut out, &mut Vec::new());
            BACKBRIF.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
        // PLIRON: rewrite `if`/`else` into `block`+`br_if` (LLVM's
        // shape). Default on — with wasm `SWITCH_GCC` this is the
        // parse_only ≤1× config (the sign split only pays once the
        // `if`s are flat). Grows CODE. `PLIRON_WBRIF=0` off; `=exit`
        // rewrites only Ifs whose both arms already exit past the if;
        // `=loop` only Ifs inside a `loop`; `=lean` those and the guard
        // of a loop (2026-12-22: bench -1,085 B, real.sh -1,399 B, kernel
        // times unchanged; `=0` and `=exit` lose hmget, hashmap and fib,
        // `=loop` fib).
        // Default `=lean` since 2026-12-22; `=all` (or `=1`) the full
        // rewrite it was before.
        match std::env::var_os("PLIRON_WBRIF").as_deref().and_then(|v| v.to_str()) {
            Some("0") => {}
            Some("exit") => rewrite_ifs_to_brif(&mut out, /* only_exits */ true, false, false),
            Some("loop") => rewrite_ifs_to_brif(&mut out, false, true, false),
            Some("all" | "1") => rewrite_ifs_to_brif(&mut out, /* only_exits */ false, false, false),
            _ => rewrite_ifs_to_brif_m(&mut out, false, true, false, true),
        }
        // PLIRON: promote If arms that both end in the same BlockParams
        // into a typed if (values on stack, one set after). Default on;
        // `PLIRON_WIFRET=0` disables.
        if !std::env::var_os("PLIRON_WIFRET").is_some_and(|v| v == "0") {
            promote_if_results(&mut out);
        }
        // PLIRON: `PLIRON_WASM_BLKHOIST=1` (opt-in), see `hoist_into_blocks`.
        // PLIRON: default on since 2026-11-17 (`=0` off).
        if !std::env::var_os("PLIRON_WASM_BLKHOIST").is_some_and(|v| v == "0") {
            hoist_into_blocks(&mut out);
        }
        // PLIRON: `PLIRON_WTHREAD` (default on since 2026-12-21, `=0` off),
        // see `thread_branches`.
        if !std::env::var_os("PLIRON_WTHREAD").is_some_and(|v| v == "0") {
            let mut n = 0;
            thread_branches(&mut out, &mut Vec::new(), &mut n);
            THREADED.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
        out
    }

    fn process(&mut self, entry: StackEntry<'a>) {
        match entry {
            StackEntry::DomSubtree(block) => {
                self.handle_dom_subtree(block);
            }
            StackEntry::EndDomSubtree => {
                self.end_dom_subtree();
            }
            StackEntry::NodeWithin(block, start) => {
                self.node_within(block, start);
            }
            StackEntry::FinishLoop(header) => {
                self.finish_loop(header);
            }
            StackEntry::FinishBlock(out) => {
                self.finish_block(out);
            }
            StackEntry::Else => {
                self.else_();
            }
            StackEntry::FinishIf(cond) => {
                self.finish_if(cond);
            }
            StackEntry::DoBranch(source, target) => {
                self.do_branch(source, target);
            }
        }
    }

    fn handle_dom_subtree(&mut self, block: Block) {
        let mut merge_node_children = self
            .cfg
            .dom_children(block)
            .filter(|child| self.merge_nodes.contains(&child))
            .collect::<Vec<_>>();
        // Sort merge nodes so highest RPO number comes first.
        merge_node_children
            .sort_unstable_by_key(|&block| std::cmp::Reverse(self.cfg.rpo_pos[block]));

        let is_loop_header = self.loop_headers.contains(&block);

        log::trace!(
            "handle_dom_subtree: block {} merge_nodes {:?} loop_header {}",
            block,
            merge_node_children,
            is_loop_header
        );

        // `merge_node_children` stack entry is popped by `EndDomSubtree`.
        self.merge_node_children.push(merge_node_children);
        self.process_stack.push(StackEntry::EndDomSubtree);

        if is_loop_header {
            // Control stack and block-list-result-stack entries are
            // popped by `FinishLoop`.
            self.ctrl_stack.push(CtrlEntry::Loop { header: block });
            self.result.push(vec![]);
            self.process_stack.push(StackEntry::FinishLoop(block));
            self.process_stack.push(StackEntry::NodeWithin(block, 0));
        } else {
            // "tail-call" to `NodeWithin` step, but use existing
            // result-stack entry.
            self.process_stack.push(StackEntry::NodeWithin(block, 0));
        }
    }

    fn end_dom_subtree(&mut self) {
        self.merge_node_children.pop();
    }

    fn finish_loop(&mut self, header: Block) {
        self.ctrl_stack.pop();
        let body = self.result.pop().unwrap();
        self.result
            .last_mut()
            .unwrap()
            .push(WasmBlock::Loop { body, header });
    }

    fn resolve_target(ctrl_stack: &[CtrlEntry], target: Block) -> WasmLabel {
        log::trace!("resolve_target: {} in stack {:?}", target, ctrl_stack);
        WasmLabel(
            u32::try_from(
                ctrl_stack
                    .iter()
                    .rev()
                    .position(|frame| frame.label() == target)
                    .expect("Target must be in control stack"),
            )
            .expect("More than 2^32 frames"),
        )
    }

    fn do_branch(&mut self, source: Block, target: &'a BlockTarget) {
        let into = self.result.last_mut().unwrap();
        log::trace!("do_branch: {} -> {:?}", source, target);
        // This will be a branch to some entry in the control stack if
        // the target is either a merge block, or is a backward branch
        // (by RPO number).
        if self.merge_nodes.contains(&target.block)
            || self.cfg.rpo_pos[target.block] <= self.cfg.rpo_pos[source]
        {
            let index = Self::resolve_target(&self.ctrl_stack[..], target.block);
            Self::do_blockparam_transfer(
                &target.args[..],
                &self.body.blocks[target.block].params[..],
                into,
            );
            into.push(WasmBlock::Br { target: index });
        } else {
            // Otherwise, we must dominate the block, so just emit it inline.
            debug_assert!(self.cfg.dominates(source, target.block));
            Self::do_blockparam_transfer(
                &target.args[..],
                &self.body.blocks[target.block].params[..],
                into,
            );
            self.process_stack
                .push(StackEntry::DomSubtree(target.block));
        }
    }

    fn do_branch_select(
        &mut self,
        selector: Value,
        targets: &'a [BlockTarget],
        default: &'a BlockTarget,
    ) {
        // PLIRON: shared edge blocks (`PLIRON_WASM_BRTAB_SHARE=1`): one
        // wrapper per distinct (target, args) among the entries that pass
        // arguments, and a direct branch for entries that pass none.
        if self.brtab_share {
            return self.do_branch_select_shared(selector, targets, default);
        }
        let into = self.result.last_mut().unwrap();
        log::trace!("do_branch_select: {:?}, default {:?}", targets, default);
        let mut body = vec![WasmBlock::Select {
            selector,
            targets: (0..targets.len())
                .map(|i| WasmLabel::new(i))
                .collect::<Vec<_>>(),
            default: WasmLabel::new(targets.len()),
        }];

        let mut extra = targets.len() + 1;
        for target in targets.iter().chain(std::iter::once(default)) {
            extra -= 1;
            let outer_body = vec![
                WasmBlock::Block {
                    body,
                    out: Block::invalid(),
                },
                WasmBlock::BlockParams {
                    from: &target.args[..],
                    to: &self.body.blocks[target.block].params[..],
                },
                WasmBlock::Br {
                    target: Self::resolve_target(&self.ctrl_stack[..], target.block).add(extra),
                },
            ];
            body = outer_body;
        }

        into.extend(body.into_iter());
    }

    /// PLIRON: `do_branch_select` with shared edge blocks. The stock form
    /// wraps the `br_table` in one `block` + param transfer + `br` per
    /// entry and the default, so a 35-entry table to 3 targets costs 36
    /// wrappers. Here entries with the same target and the same argument
    /// values share one wrapper (the transfer is identical), and an entry
    /// with no arguments names its target's label directly (the wrapper
    /// would only forward a `br`). Wrapper `g` (0 innermost) is exited by
    /// label `g`; a direct entry's label is its target's depth plus the
    /// `W` wrappers around the `br_table`, and wrapper `g`'s own `br` adds
    /// the `W - 1 - g` wrappers still around it.
    fn do_branch_select_shared(
        &mut self,
        selector: Value,
        targets: &'a [BlockTarget],
        default: &'a BlockTarget,
    ) {
        let entries: Vec<&'a BlockTarget> =
            targets.iter().chain(std::iter::once(default)).collect();
        let mut groups: Vec<&'a BlockTarget> = Vec::new();
        let mut slot: Vec<Option<usize>> = Vec::with_capacity(entries.len());
        for t in &entries {
            if t.args.is_empty() {
                slot.push(None);
                continue;
            }
            let g = match groups
                .iter()
                .position(|u| u.block == t.block && u.args == t.args)
            {
                Some(g) => g,
                None => {
                    groups.push(t);
                    groups.len() - 1
                }
            };
            slot.push(Some(g));
        }
        let w = groups.len();
        let label = |i: usize, ctrl: &[CtrlEntry]| -> WasmLabel {
            match slot[i] {
                Some(g) => WasmLabel::new(g),
                None => Self::resolve_target(ctrl, entries[i].block).add(w),
            }
        };
        let n = targets.len();
        let mut body = vec![WasmBlock::Select {
            selector,
            targets: (0..n)
                .map(|i| label(i, &self.ctrl_stack[..]))
                .collect::<Vec<_>>(),
            default: label(n, &self.ctrl_stack[..]),
        }];
        for (g, target) in groups.iter().enumerate() {
            body = vec![
                WasmBlock::Block {
                    body,
                    out: Block::invalid(),
                },
                WasmBlock::BlockParams {
                    from: &target.args[..],
                    to: &self.body.blocks[target.block].params[..],
                },
                WasmBlock::Br {
                    target: Self::resolve_target(&self.ctrl_stack[..], target.block)
                        .add(w - 1 - g),
                },
            ];
        }
        self.result.last_mut().unwrap().extend(body);
    }

    fn do_blockparam_transfer(
        from: &'a [Value],
        to: &'a [(Type, Value)],
        into: &mut Vec<WasmBlock<'a>>,
    ) {
        into.push(WasmBlock::BlockParams { from, to });
    }

    fn finish_block(&mut self, out: Block) {
        self.ctrl_stack.pop();
        let body = self.result.pop().unwrap();
        self.result
            .last_mut()
            .unwrap()
            .push(WasmBlock::Block { body, out });
    }

    fn else_(&mut self) {
        self.result.push(vec![]);
    }

    fn finish_if(&mut self, cond: Value) {
        let else_body = self.result.pop().unwrap();
        let if_body = self.result.pop().unwrap();
        self.ctrl_stack.pop();
        self.result.last_mut().unwrap().push(WasmBlock::If {
            cond,
            if_true: if_body,
            if_false: else_body,
            results: None,
        });
    }

    fn node_within(&mut self, block: Block, merge_node_start: usize) {
        let merge_nodes = self.merge_node_children.last().unwrap();
        log::trace!("node_within: block {} merge_nodes {:?}", block, merge_nodes);
        let merge_nodes = &merge_nodes[merge_node_start..];
        let into = self.result.last_mut().unwrap();

        if let Some(&first) = merge_nodes.first() {
            // Post-`first` body.
            self.process_stack.push(StackEntry::DomSubtree(first));
            // Block with `first` as its out-label (forward label).
            self.ctrl_stack.push(CtrlEntry::Block { out: first });
            self.result.push(vec![]);
            self.process_stack.push(StackEntry::FinishBlock(first));
            self.process_stack
                .push(StackEntry::NodeWithin(block, merge_node_start + 1));
        } else {
            // Leaf node: emit contents!
            into.push(WasmBlock::Leaf { block });
            match &self.body.blocks[block].terminator {
                &Terminator::Br { ref target } => {
                    self.process_stack.push(StackEntry::DoBranch(block, target));
                }
                &Terminator::CondBr {
                    cond,
                    ref if_true,
                    ref if_false,
                } => {
                    // PLIRON: avoid `if`/`else` when both arms are labeled
                    // branches (merge/backedge). Same join → select-merge;
                    // different joins → `block`+`br_if` fork. `PLIRON_WSEL=0`
                    // / `PLIRON_WBFORK=0` revert each to stock IfThenElse.
                    let t_ctrl = self.is_stack_target(block, if_true);
                    let f_ctrl = self.is_stack_target(block, if_false);
                    if !std::env::var_os("PLIRON_WSEL").is_some_and(|v| v == "0")
                        && t_ctrl
                        && f_ctrl
                        && if_true.block == if_false.block
                        && if_true.args.len() == if_false.args.len()
                        && if_true.args.len()
                            == self.body.blocks[if_true.block].params.len()
                    {
                        self.emit_select_join(cond, if_true, if_false);
                    } else if std::env::var_os("PLIRON_WBFORK").is_some_and(|v| v == "1")
                        && t_ctrl
                        && f_ctrl
                        && if_true.block != if_false.block
                    {
                        // Opt-in: removes if/else but grows CODE (~+7 KiB
                        // regex) — extra block/br and denser local traffic.
                        self.emit_brif_fork(cond, if_true, if_false);
                    } else {
                        self.ctrl_stack.push(CtrlEntry::IfThenElse);
                        self.process_stack.push(StackEntry::FinishIf(cond));
                        self.process_stack
                            .push(StackEntry::DoBranch(block, if_false));
                        self.process_stack.push(StackEntry::Else);
                        self.process_stack
                            .push(StackEntry::DoBranch(block, if_true));
                        self.result.push(vec![]); // if-body
                    }
                }
                &Terminator::Select {
                    value,
                    ref targets,
                    ref default,
                } => {
                    self.do_branch_select(value, targets, default);
                }
                &Terminator::Return { ref values } => {
                    into.push(WasmBlock::Return { values });
                }
                &Terminator::Unreachable | &Terminator::None => {
                    into.push(WasmBlock::Unreachable);
                }
            }
        }
    }

    /// Target is reached by a labeled `br` (merge node or backedge),
    /// not by inlining a dominated subtree.
    fn is_stack_target(&self, source: Block, t: &BlockTarget) -> bool {
        self.merge_nodes.contains(&t.block)
            || self.cfg.rpo_pos[t.block] <= self.cfg.rpo_pos[source]
    }

    /// PLIRON: `brif c, B(args_t), B(args_f)` → select each arg, `br B`.
    fn emit_select_join(&mut self, cond: Value, if_true: &'a BlockTarget, if_false: &'a BlockTarget) {
        let into = self.result.last_mut().unwrap();
        let params = &self.body.blocks[if_true.block].params;
        into.push(WasmBlock::SelectJoin {
            cond,
            if_true: &if_true.args[..],
            if_false: &if_false.args[..],
            to: params,
        });
        let index = Self::resolve_target(&self.ctrl_stack[..], if_true.block);
        into.push(WasmBlock::Br { target: index });
    }

    /// PLIRON: `brif c, T, F` (T≠F, both labeled) →
    /// ```text
    /// block          ;; false-skip
    ///   br_if 0      ;; cond true → skip false arm
    ///   params_F; br F+1
    /// end
    /// params_T; br T
    /// ```
    fn emit_brif_fork(
        &mut self,
        cond: Value,
        if_true: &'a BlockTarget,
        if_false: &'a BlockTarget,
    ) {
        let t_lab = Self::resolve_target(&self.ctrl_stack[..], if_true.block);
        let f_lab = Self::resolve_target(&self.ctrl_stack[..], if_false.block);
        let mut false_body = Vec::new();
        false_body.push(WasmBlock::BrIf {
            cond,
            target: WasmLabel(0),
        });
        Self::do_blockparam_transfer(
            &if_false.args[..],
            &self.body.blocks[if_false.block].params[..],
            &mut false_body,
        );
        false_body.push(WasmBlock::Br {
            target: f_lab.add(1),
        });
        let into = self.result.last_mut().unwrap();
        into.push(WasmBlock::Block {
            body: false_body,
            out: Block::invalid(),
        });
        Self::do_blockparam_transfer(
            &if_true.args[..],
            &self.body.blocks[if_true.block].params[..],
            into,
        );
        into.push(WasmBlock::Br { target: t_lab });
    }
}

/// PLIRON (reporting, `PLIRON_WASM_COALSTATS`): back edges `close_back_edges`
/// turned into one `br_if`.
pub static BACKBRIF: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BACKBRIF_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a branch in `arm` names the frame `depth` levels out of the
/// arm's top (0 = the construct that holds the arm).
fn names_label(arm: &[WasmBlock<'_>], depth: u32) -> bool {
    arm.iter().any(|b| match b {
        WasmBlock::Br { target }
        | WasmBlock::BrIf { target, .. }
        | WasmBlock::BrIfMoves { target, .. } => target.index() == depth,
        WasmBlock::Select {
            targets, default, ..
        } => default.index() == depth || targets.iter().any(|t| t.index() == depth),
        WasmBlock::Block { body, .. } | WasmBlock::Loop { body, .. } => {
            names_label(body, depth + 1)
        }
        WasmBlock::If {
            if_true, if_false, ..
        } => names_label(if_true, depth + 1) || names_label(if_false, depth + 1),
        _ => false,
    })
}

/// Shift every label in `arm` that names a frame outside the removed
/// construct (index > nesting depth) down by one.
fn unwrap_labels(arm: &mut [WasmBlock<'_>], depth: u32) {
    for b in arm {
        match b {
            WasmBlock::Br { target }
            | WasmBlock::BrIf { target, .. }
            | WasmBlock::BrIfMoves { target, .. } => {
                if target.index() > depth {
                    target.0 -= 1;
                }
            }
            WasmBlock::Select {
                targets, default, ..
            } => {
                for t in targets.iter_mut().chain(std::iter::once(default)) {
                    if t.index() > depth {
                        t.0 -= 1;
                    }
                }
            }
            WasmBlock::Block { body, .. } | WasmBlock::Loop { body, .. } => {
                unwrap_labels(body, depth + 1)
            }
            WasmBlock::If {
                if_true, if_false, ..
            } => {
                unwrap_labels(if_true, depth + 1);
                unwrap_labels(if_false, depth + 1);
            }
            _ => {}
        }
    }
}

struct BackCx<'a, 'c> {
    body: &'a FunctionBody,
    locals: &'c Localifier,
    trees: &'c Trees,
}

/// The locals that lowering `v` reads: its own local, or, for a
/// rematerialized or tree-owned value (emitted in place, operands and
/// all: `lower_value` / `lower_inst`), the locals of its operands.
fn value_locals(cx: &BackCx<'_, '_>, v: Value, out: &mut Bitset) {
    let mut work = vec![v];
    while let Some(v) = work.pop() {
        let v = cx.body.resolve_alias(v);
        if cx.trees.remat.contains(&v) || cx.trees.owner.contains_key(&v) {
            if let ValueDef::Operator(_, args, _) = &cx.body.values[v] {
                work.extend(cx.body.arg_pool[*args].iter().copied());
            }
            continue;
        }
        for l in cx.locals.values[v].iter() {
            out.insert(l.index() as u32);
        }
        if let ValueDef::PickOutput(orig, idx, _) = cx.body.values[v] {
            if let Some(l) = cx.locals.values[orig].get(idx as usize) {
                out.insert(l.index() as u32);
            }
        }
    }
}

/// PLIRON (`PLIRON_WBACKBRIF`, default on, `=0` off): a latch `brif c, H(args), E(eargs)`
/// with `H` a loop header the If's arm branches back to is emitted by
/// stackify as
/// ```text
/// <latch>; c; if; <H's param moves>; br H; else; <E: moves, br or code>; end
/// ```
/// (and `rewrite_ifs_to_brif` makes that `block`+`br_if`). LLVM closes
/// the loop with one conditional branch:
/// ```text
/// <latch>; c; <H's param moves>; br_if H; <E>
/// ```
/// The moves then also run when the loop exits, so the rewrite is taken
/// only when no local they write is read on the way out: not by `E`'s
/// edge arguments (operands of rematerialized ones included) and not live
/// on entry to `E` (`Localifier::live_in`).
/// The condition is read before the moves, as before. A back edge on the
/// false side branches on `i32.eqz c`. `frames` holds, outermost first,
/// the loop header of each enclosing frame (`None` for a block or an if).
/// Returns the number of rewrites.
fn close_back_edges<'a>(
    cx: &BackCx<'a, '_>,
    list: &mut Vec<WasmBlock<'a>>,
    frames: &mut Vec<Option<Block>>,
) -> u64 {
    let (body, locals) = (cx.body, cx.locals);
    let mut n = 0;
    let mut i = 0;
    while i < list.len() {
        match &mut list[i] {
            WasmBlock::Block { body: inner, .. } => {
                frames.push(None);
                n += close_back_edges(cx, inner, frames);
                frames.pop();
            }
            WasmBlock::Loop { body: inner, header } => {
                frames.push(Some(*header));
                n += close_back_edges(cx, inner, frames);
                frames.pop();
            }
            WasmBlock::If {
                if_true, if_false, ..
            } => {
                frames.push(None);
                n += close_back_edges(cx, if_true, frames);
                n += close_back_edges(cx, if_false, frames);
                frames.pop();
            }
            _ => {}
        }
        let rewritten = (|| {
            let WasmBlock::Leaf { block: latch } = list.get(i.checked_sub(1)?)? else {
                return None;
            };
            let Terminator::CondBr {
                cond: tcond,
                ref if_true,
                ref if_false,
            } = body.blocks[*latch].terminator
            else {
                return None;
            };
            let WasmBlock::If {
                cond,
                if_true: arm_t,
                if_false: arm_f,
                results: None,
            } = &list[i]
            else {
                return None;
            };
            if *cond != tcond {
                return None;
            }
            // `[BlockParams; Br k]` to the loop frame of `t.block`.
            let back = |arm: &[WasmBlock<'a>], t: &BlockTarget| -> Option<(
                &'a [Value],
                &'a [(Type, Value)],
                u32,
            )> {
                let (from, to, k) = match arm {
                    [WasmBlock::BlockParams { from, to }, WasmBlock::Br { target }] => {
                        (*from, *to, target.index())
                    }
                    _ => return None,
                };
                let k1 = k as usize;
                if k1 == 0 || k1 > frames.len() || frames[frames.len() - k1] != Some(t.block) {
                    return None;
                }
                if from.len() != to.len() || from.len() != t.args.len() {
                    return None;
                }
                Some((from, to, k))
            };
            let (from, to, k, negate, exit, exit_t) = if let Some((f, t, k)) = back(arm_t, if_true)
            {
                (f, t, k, false, arm_f, if_false)
            } else if let Some((f, t, k)) = back(arm_f, if_false) {
                (f, t, k, true, arm_t, if_true)
            } else {
                return None;
            };
            if exit_t.block == (if negate { if_false.block } else { if_true.block }) {
                return None;
            }
            if names_label(exit, 0) {
                return None;
            }
            // Locals the back-edge moves write (identity transfers emit
            // nothing, as in the `BlockParams` lowering).
            let mut written = Bitset::default();
            for (&f, &(_, p)) in from.iter().zip(to.iter()) {
                let tl = &locals.values[p];
                if tl.is_empty() {
                    continue;
                }
                let fr = body.resolve_alias(f);
                let fl = &locals.values[fr];
                if fl.len() == 1 && tl.len() == 1 && fl[0] == tl[0] {
                    continue;
                }
                for l in tl.iter() {
                    written.insert(l.index() as u32);
                }
            }
            let mut read = locals.live_in[exit_t.block].clone();
            for &a in exit_t.args.iter() {
                value_locals(cx, a, &mut read);
            }
            if written.iter().any(|l| read.contains(l)) {
                return None;
            }
            Some((*cond, negate, from, to, k - 1))
        })();
        let Some((cond, negate, from, to, target)) = rewritten else {
            i += 1;
            continue;
        };
        // Bisecting: `PLIRON_WBACKBRIF_LIMIT=N` takes only the first N
        // rewrites of the process.
        if let Some(lim) = std::env::var("PLIRON_WBACKBRIF_LIMIT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            if BACKBRIF_SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= lim {
                i += 1;
                continue;
            }
        }
        let WasmBlock::If {
            if_true, if_false, ..
        } = &mut list[i]
        else {
            unreachable!()
        };
        let mut exit = if negate {
            std::mem::take(if_true)
        } else {
            std::mem::take(if_false)
        };
        unwrap_labels(&mut exit, 0);
        let len = exit.len();
        list.splice(
            i..i + 1,
            std::iter::once(WasmBlock::BrIfMoves {
                cond,
                negate,
                from,
                to,
                target: WasmLabel(target),
            })
            .chain(exit),
        );
        n += 1;
        // The exit arm was already visited inside the If.
        i += 1 + len;
    }
    n
}

/// PLIRON (reporting, `PLIRON_WASM_COALSTATS`): branch labels and tail
/// `br`s `thread_branches` changed.
pub static THREADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where control goes, for `thread_branches`: the label of the frame at a
/// position of the frame stack, the function's end, or somewhere no label
/// names.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Cont {
    Label(usize),
    FuncEnd,
    Opaque,
}

/// A frame on `thread_branches`' stack. `canon` is the stack position of
/// the outermost frame whose label is the same place as this frame's
/// label; `after`, for a loop, is where falling off its end goes.
struct ThreadFrame {
    is_loop: bool,
    canon: usize,
    after: Cont,
}

/// PLIRON (`PLIRON_WTHREAD`, default on, `=0` off): branch threading on the finished tree.
/// Reaching a `block`'s (or untyped `if`'s) label is reaching what follows
/// its `end`: a `br k` right after it (skipping empty transfers), or, when
/// it is the last thing in its parent, the parent's own label (`block`,
/// `if`) or what follows the parent (`loop`, whose label is its start).
/// Every `br`, `br_if`, `br_table` entry and back-edge `br_if` moves to the
/// outermost label that is the same place, and a `br` that ends a body and
/// goes where falling off that body goes is dropped. All block types here
/// are empty, so a label jump leaves the same operand stack at either
/// label; typed `if`s (`promote_if_results`) are neither threaded into
/// nor through. Blocks no branch names any more are left for wpeep's
/// unused-block elision.
fn thread_branches<'a>(list: &mut Vec<WasmBlock<'a>>, st: &mut Vec<ThreadFrame>, n: &mut u64) {
    // A label index at this level (0 = the frame that holds `list`).
    let label = |st: &Vec<ThreadFrame>, k: u32| -> Cont {
        let k = k as usize;
        if k >= st.len() {
            return Cont::FuncEnd;
        }
        Cont::Label(st[st.len() - 1 - k].canon)
    };
    // Where falling off the end of `list` goes.
    let fall = |st: &Vec<ThreadFrame>| -> Cont {
        match st.last() {
            None => Cont::FuncEnd,
            Some(f) if f.is_loop => f.after,
            Some(f) => Cont::Label(f.canon),
        }
    };
    let empty = |b: &WasmBlock<'_>| matches!(b, WasmBlock::BlockParams { from, to } if from.is_empty() && to.is_empty());
    let retarget = |st: &Vec<ThreadFrame>, t: &mut WasmLabel, n: &mut u64| {
        if let Cont::Label(p) = label(st, t.0) {
            let k = (st.len() - 1 - p) as u32;
            if k != t.0 {
                t.0 = k;
                *n += 1;
            }
        }
    };
    for i in 0..list.len() {
        // What follows element i.
        let after = match list[i + 1..].iter().find(|b| !empty(b)) {
            Some(WasmBlock::Br { target }) => label(st, target.0),
            None => fall(st),
            Some(_) => Cont::Opaque,
        };
        let me = st.len();
        match &mut list[i] {
            WasmBlock::Block { body, .. } => {
                let canon = match after {
                    Cont::Label(p) => p,
                    _ => me,
                };
                st.push(ThreadFrame {
                    is_loop: false,
                    canon,
                    after: Cont::Opaque,
                });
                thread_branches(body, st, n);
                st.pop();
            }
            WasmBlock::Loop { body, .. } => {
                st.push(ThreadFrame {
                    is_loop: true,
                    canon: me,
                    after,
                });
                thread_branches(body, st, n);
                st.pop();
            }
            WasmBlock::If {
                if_true,
                if_false,
                results,
                ..
            } => {
                let canon = match after {
                    Cont::Label(p) if results.is_none() => p,
                    _ => me,
                };
                st.push(ThreadFrame {
                    is_loop: false,
                    canon,
                    // A typed `if`'s arm cannot fall into an outer label.
                    after: Cont::Opaque,
                });
                if results.is_some() {
                    // Nothing inside may name a label past a typed `if`
                    // through it: its arms end with results on the stack.
                    let f = st.last_mut().unwrap();
                    f.is_loop = true;
                    f.after = Cont::Opaque;
                }
                thread_branches(if_true, st, n);
                thread_branches(if_false, st, n);
                st.pop();
            }
            WasmBlock::Br { target }
            | WasmBlock::BrIf { target, .. }
            | WasmBlock::BrIfMoves { target, .. } => retarget(st, target, n),
            WasmBlock::Select {
                targets, default, ..
            } => {
                for t in targets.iter_mut() {
                    retarget(st, t, n);
                }
                retarget(st, default, n);
            }
            _ => {}
        }
    }
    // A tail `br` to where the body falls anyway.
    if let Some(WasmBlock::Br { target }) = list.last() {
        let pushes = list.len() >= 2
            && matches!(&list[list.len() - 2], WasmBlock::BlockParams { from, to } if to.is_empty() && !from.is_empty());
        if let (Cont::Label(a), Cont::Label(b)) = (label(st, target.0), fall(st)) {
            if a == b && !pushes {
                list.pop();
                *n += 1;
            }
        }
    }
}

/// PLIRON: single-pred CondBr arm that only rematerializes constants
/// and jumps to a multi-pred join — the `Result::Err` / `len == 0`
/// shape. Without a merge label, stackify inlines it into the `if` arm
/// so V8 sees block-arg moves on the hot edge.
fn trivial_cold_tails(body: &FunctionBody) -> HashSet<Block> {
    let mut out = HashSet::default();
    for (b, def) in body.blocks.entries() {
        if b == body.entry || def.preds.len() != 1 || def.insts.len() > 8 {
            continue;
        }
        let pred = def.preds[0];
        let Terminator::CondBr {
            if_true, if_false, ..
        } = &body.blocks[pred].terminator
        else {
            continue;
        };
        if if_true.block != b && if_false.block != b {
            continue;
        }
        let Terminator::Br { target } = &def.terminator else {
            continue;
        };
        if body.blocks[target.block].preds.len() < 2 {
            continue;
        }
        // Const-only *payload* (Err tag / None): not a live Ok value.
        // Otherwise both CondBr arms look like empty→join tails and the
        // hot arm gets labeled too.
        if !def.insts.iter().all(|&v| is_remat_const(body, v)) {
            continue;
        }
        if !target.args.iter().all(|&v| is_remat_const(body, v)) {
            continue;
        }
        out.insert(b);
    }
    out
}

fn is_remat_const(body: &FunctionBody, v: Value) -> bool {
    match &body.values[v] {
        ValueDef::Operator(
            Operator::I32Const { .. }
            | Operator::I64Const { .. }
            | Operator::F32Const { .. }
            | Operator::F64Const { .. }
            | Operator::RefNull { .. }
            | Operator::Nop,
            ..,
        ) => true,
        _ => false,
    }
}

/// PLIRON: bump `Br`/`BrIf`/`br_table` labels that escape `body` by
/// `extra` (wrapping new `block`s around an arm). Labels that target a
/// construct nested inside `body` stay put — a naive +1 on every label
/// retargets an inner `br 0` at the wrapper and miscompiles (hmget hang,
/// sortw/`strwork` unreachable, parse_only wrong ret under
/// `PLIRON_WBRIF=exit`).
fn bump_br_labels<'a>(body: &mut [WasmBlock<'a>], extra: u32) {
    bump_br_labels_at(body, extra, 0);
}

fn bump_br_labels_at<'a>(body: &mut [WasmBlock<'a>], extra: u32, depth: u32) {
    for b in body {
        match b {
            WasmBlock::Br { target }
            | WasmBlock::BrIf { target, .. }
            | WasmBlock::BrIfMoves { target, .. } => {
                if target.index() >= depth {
                    target.0 = target.0.saturating_add(extra);
                }
            }
            WasmBlock::Block { body, .. } | WasmBlock::Loop { body, .. } => {
                bump_br_labels_at(body, extra, depth + 1);
            }
            WasmBlock::If {
                if_true,
                if_false,
                ..
            } => {
                bump_br_labels_at(if_true, extra, depth + 1);
                bump_br_labels_at(if_false, extra, depth + 1);
            }
            WasmBlock::Select { targets, default, .. } => {
                for t in targets {
                    if t.index() >= depth {
                        t.0 = t.0.saturating_add(extra);
                    }
                }
                if default.index() >= depth {
                    default.0 = default.0.saturating_add(extra);
                }
            }
            _ => {}
        }
    }
}

/// Whether the arm's final branch already leaves the (old) `if` to a
/// label at depth ≥ 1 — i.e. it does not rely on falling through the
/// `if`'s own end. Trailing `br 0` is fallthrough-equivalent.
fn arm_exits_past_if(arm: &[WasmBlock<'_>]) -> bool {
    match arm.last() {
        Some(WasmBlock::Br { target }) if target.index() >= 1 => true,
        Some(WasmBlock::Return { .. }) | Some(WasmBlock::Unreachable) => true,
        _ => false,
    }
}

/// Strip a trailing `br 0` (fallthrough to the old `if` end).
fn strip_trailing_br0<'a>(arm: &mut Vec<WasmBlock<'a>>) {
    if let Some(WasmBlock::Br { target }) = arm.last() {
        if target.index() == 0 {
            arm.pop();
        }
    }
}

/// PLIRON: `If { cond, T, F }` →
/// ```text
/// block          ;; outer join (= old if end)
///   block        ;; skip-false when cond
///     br_if 0    ;; cond true → true arm
///     F'         ;; false arm (labels +1)
///     br 1       ;; to outer, if F' would fall through
///   end
///   T'           ;; true arm (labels unchanged vs old if)
/// end
/// ```
fn rewrite_ifs_to_brif<'a>(
    body: &mut Vec<WasmBlock<'a>>,
    only_exits: bool,
    only_loops: bool,
    in_loop: bool,
) {
    rewrite_ifs_to_brif_m(body, only_exits, only_loops, in_loop, false)
}

/// A `loop` at the top level of `arm` or in its blocks (not its `if`s).
fn has_loop(arm: &[WasmBlock<'_>]) -> bool {
    arm.iter().any(|b| match b {
        WasmBlock::Loop { .. } => true,
        WasmBlock::Block { body, .. } => has_loop(body),
        _ => false,
    })
}

/// An arm with no code of its own: edge moves at most, then at most one
/// `br`.
fn arm_trivial(arm: &[WasmBlock<'_>]) -> bool {
    let body = match arm.last() {
        Some(WasmBlock::Br { .. }) => &arm[..arm.len() - 1],
        _ => arm,
    };
    body.iter().all(|b| matches!(b, WasmBlock::BlockParams { .. }))
}

fn rewrite_ifs_to_brif_m<'a>(
    body: &mut Vec<WasmBlock<'a>>,
    only_exits: bool,
    only_loops: bool,
    in_loop: bool,
    lean: bool,
) {
    let mut i = 0;
    while i < body.len() {
        // Recurse first so nested Ifs rewrite bottom-up.
        match &mut body[i] {
            WasmBlock::Block { body: inner, .. } => {
                rewrite_ifs_to_brif_m(inner, only_exits, only_loops, in_loop, lean);
            }
            WasmBlock::Loop { body: inner, .. } => {
                rewrite_ifs_to_brif_m(inner, only_exits, only_loops, true, lean);
            }
            WasmBlock::If {
                if_true, if_false, ..
            } => {
                rewrite_ifs_to_brif_m(if_true, only_exits, only_loops, in_loop, lean);
                rewrite_ifs_to_brif_m(if_false, only_exits, only_loops, in_loop, lean);
            }
            _ => {}
        }
        // `=loop`: only Ifs inside a loop. `=lean`: also, outside loops,
        // the guard of a loop (one arm with no code of its own, a loop
        // in the other: looprot's zero-trip test, `fib`'s `n < 2`).
        if only_loops && !in_loop {
            let lean_ok = lean
                && matches!(&body[i], WasmBlock::If { if_true, if_false, .. }
                    if (arm_trivial(if_true) && has_loop(if_false))
                        || (arm_trivial(if_false) && has_loop(if_true)));
            if !lean_ok {
                i += 1;
                continue;
            }
        }
        let Some((cond, mut if_true, mut if_false, results)) = (match &mut body[i] {
            WasmBlock::If {
                cond,
                if_true,
                if_false,
                results,
            } => Some((
                *cond,
                std::mem::take(if_true),
                std::mem::take(if_false),
                *results,
            )),
            _ => None,
        }) else {
            i += 1;
            continue;
        };
        let false_exits = arm_exits_past_if(&if_false);
        let true_exits = arm_exits_past_if(&if_true);
        if only_exits && !(false_exits && true_exits) {
            // Put the If back; only_exits skips fallthrough diamonds.
            body[i] = WasmBlock::If {
                cond,
                if_true,
                if_false,
                results,
            };
            i += 1;
            continue;
        }
        // Typed-`if` results live on the operand stack; the block+br_if
        // shape has no place for them. Leave those Ifs alone (WIFRET runs
        // after us, so this is a defensive skip for any earlier setter).
        if results.is_some() {
            body[i] = WasmBlock::If {
                cond,
                if_true,
                if_false,
                results,
            };
            i += 1;
            continue;
        }
        strip_trailing_br0(&mut if_false);
        strip_trailing_br0(&mut if_true);
        bump_br_labels(&mut if_false, 1);
        let mut inner_body = Vec::with_capacity(if_false.len() + 2);
        inner_body.push(WasmBlock::BrIf {
            cond,
            target: WasmLabel(0),
        });
        inner_body.append(&mut if_false);
        if !false_exits {
            // Skip the true arm: branch to the outer block's end.
            inner_body.push(WasmBlock::Br {
                target: WasmLabel(1),
            });
        }
        let outer = WasmBlock::Block {
            body: {
                let mut v = Vec::with_capacity(if_true.len() + 1);
                v.push(WasmBlock::Block {
                    body: inner_body,
                    out: Block::invalid(),
                });
                v.append(&mut if_true);
                v
            },
            out: Block::invalid(),
        };
        body[i] = outer;
        i += 1;
    }
}

/// PLIRON: straight-line code that may move into a following `block`:
/// a leaf (its instructions leave nothing on the operand stack) or a
/// parameter transfer that reads and writes locals only. A transfer with
/// an empty side moves typed-`if` results through the operand stack
/// (`promote_if_results`) and stays where it is.
fn hoistable(b: &WasmBlock<'_>) -> bool {
    match b {
        WasmBlock::Leaf { .. } => true,
        WasmBlock::BlockParams { from, to } => from.is_empty() == to.is_empty(),
        _ => false,
    }
}

/// PLIRON: `PLIRON_WASM_BLKHOIST=1` (opt-in). A `block` opener emitted
/// after straight-line code (a merge node's `block` opened after its
/// dominating leaf, the `block` of the if -> `block`+`br_if` rewrite
/// opened after the leaf that computes the condition's inputs) separates
/// a value from its first use: the leaf ends in `local.set X`, the
/// openers follow, then `local.get X` (224,868 times in the 2026-11-16
/// dsa module, never in LLVM's). Entering a `block` with an empty type
/// does nothing, and leaves and local-only transfers contain no branch,
/// so the run of them right before a `block` moves to the front of its
/// body unchanged in meaning and in every label depth; repeated inward,
/// the leaf ends next to its use and `wpeep` drops the `set; get` pair
/// (one use) or makes it a `local.tee`. Never into a `loop` (the code
/// would run on every iteration).
fn hoist_into_blocks<'a>(body: &mut Vec<WasmBlock<'a>>) {
    let mut i = 0;
    while i < body.len() {
        if matches!(body[i], WasmBlock::Block { .. }) {
            let mut s = i;
            while s > 0 && hoistable(&body[s - 1]) {
                s -= 1;
            }
            if s < i {
                let run: Vec<WasmBlock<'a>> = body.drain(s..i).collect();
                i = s;
                if let WasmBlock::Block { body: inner, .. } = &mut body[i] {
                    inner.splice(0..0, run);
                }
            }
        }
        match &mut body[i] {
            WasmBlock::Block { body: inner, .. } | WasmBlock::Loop { body: inner, .. } => {
                hoist_into_blocks(inner);
            }
            WasmBlock::If {
                if_true, if_false, ..
            } => {
                hoist_into_blocks(if_true);
                hoist_into_blocks(if_false);
            }
            _ => {}
        }
        i += 1;
    }
}

/// Strip a trailing `BlockParams` (+ optional trailing `Br`) from an
/// if arm. Returns `(from, to, br_target)`.
fn take_trailing_params<'a>(
    arm: &mut Vec<WasmBlock<'a>>,
) -> Option<(&'a [Value], &'a [(Type, Value)], Option<WasmLabel>)> {
    let br = match arm.last() {
        Some(WasmBlock::Br { target }) => {
            let t = *target;
            arm.pop();
            Some(t)
        }
        _ => None,
    };
    match arm.last() {
        Some(WasmBlock::BlockParams { from, to }) => {
            let from = *from;
            let to = *to;
            arm.pop();
            Some((from, to, br))
        }
        _ => {
            if let Some(t) = br {
                arm.push(WasmBlock::Br { target: t });
            }
            None
        }
    }
}

fn restore_trailing_params<'a>(
    arm: &mut Vec<WasmBlock<'a>>,
    from: &'a [Value],
    to: &'a [(Type, Value)],
    br: Option<WasmLabel>,
) {
    arm.push(WasmBlock::BlockParams { from, to });
    if let Some(t) = br {
        arm.push(WasmBlock::Br { target: t });
    }
}

/// PLIRON: `If` whose arms both end in `BlockParams` to the same
/// merge → typed `if (result …)` leaving the edge args on the stack,
/// then one `local.set` after the if (+ the shared `br` if any).
/// Saves one arm's worth of `local.set`s. Multi-param uses a module
/// functype (`BlockTypeIntern`).
fn promote_if_results<'a>(body: &mut Vec<WasmBlock<'a>>) {
    let mut i = 0;
    while i < body.len() {
        match &mut body[i] {
            WasmBlock::Block { body: inner, .. } | WasmBlock::Loop { body: inner, .. } => {
                promote_if_results(inner);
            }
            WasmBlock::If {
                if_true, if_false, ..
            } => {
                promote_if_results(if_true);
                promote_if_results(if_false);
            }
            _ => {}
        }
        let promoted = (|| {
            let WasmBlock::If {
                if_true,
                if_false,
                results,
                ..
            } = &mut body[i]
            else {
                return None;
            };
            if results.is_some() {
                return None;
            }
            let (from_t, to_t, br_t) = take_trailing_params(if_true)?;
            let (from_f, to_f, br_f) = match take_trailing_params(if_false) {
                Some(x) => x,
                None => {
                    restore_trailing_params(if_true, from_t, to_t, br_t);
                    return None;
                }
            };
            // Same `to` merge (any arity); matching exit br (or both
            // none/br0). Multi-param needs a module functype — only
            // while `compile_with_block_types` allows it.
            let br_ok = match (br_t, br_f) {
                (None, None) => true,
                (Some(a), Some(b)) if a.index() == b.index() => true,
                (Some(a), None) | (None, Some(a)) if a.index() == 0 => true,
                _ => false,
            };
            // Multi-param typed if: opt-in (`PLIRON_WIFRET_MULTI=1`) and
            // only when `compile_with_block_types` is active. Default off
            // — even all-moves sites grew regex-wasm CODE (gets + typeidx
            // LEBs outweighed the saved arm sets; 2026-10-28).
            let multi = to_t.len() > 1
                && super::allow_multi_wifret()
                && std::env::var_os("PLIRON_WIFRET_MULTI")
                    .is_some_and(|v| v != "0" && v != "false");
            let arity_ok = to_t.len() == 1 || multi;
            if to_t.as_ptr() != to_f.as_ptr() || to_t.is_empty() || !br_ok || !arity_ok {
                restore_trailing_params(if_true, from_t, to_t, br_t);
                restore_trailing_params(if_false, from_f, to_f, br_f);
                return None;
            }
            if_true.push(WasmBlock::BlockParams {
                from: from_t,
                to: &[],
            });
            if_false.push(WasmBlock::BlockParams {
                from: from_f,
                to: &[],
            });
            *results = Some(to_t);
            // Shared exit: prefer the non-zero depth; br 0 is fallthrough.
            let br = match (br_t, br_f) {
                (Some(a), _) if a.index() > 0 => Some(a),
                (_, Some(b)) if b.index() > 0 => Some(b),
                _ => None,
            };
            Some((to_t, br))
        })();
        if let Some((to, br)) = promoted {
            let mut insert_at = i + 1;
            body.insert(
                insert_at,
                WasmBlock::BlockParams {
                    from: &[],
                    to,
                },
            );
            insert_at += 1;
            if let Some(t) = br {
                // Labels were relative to inside the if; after the if
                // they are one depth shallower.
                let t = WasmLabel(t.index().saturating_sub(1));
                body.insert(insert_at, WasmBlock::Br { target: t });
                i = insert_at + 1;
            } else {
                i = insert_at;
            }
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod bump_tests {
    use super::*;

    fn br(d: u32) -> WasmBlock<'static> {
        WasmBlock::Br {
            target: WasmLabel(d),
        }
    }

    #[test]
    fn nested_br0_stays_local() {
        // Wrapping an arm in one `block` must not retarget an inner `br 0`.
        let mut arm = vec![
            WasmBlock::Block {
                body: vec![br(0), br(1)],
                out: Block::invalid(),
            },
            br(1),
        ];
        bump_br_labels(&mut arm, 1);
        match &arm[0] {
            WasmBlock::Block { body, .. } => {
                assert!(
                    matches!(body[0], WasmBlock::Br { target } if target.0 == 0),
                    "nested br 0 must stay"
                );
                assert!(
                    matches!(body[1], WasmBlock::Br { target } if target.0 == 2),
                    "nested br 1 escapes → 2"
                );
            }
            _ => panic!("expected Block"),
        }
        assert!(
            matches!(arm[1], WasmBlock::Br { target } if target.0 == 2),
            "top-level br 1 escapes → 2"
        );
    }
}
