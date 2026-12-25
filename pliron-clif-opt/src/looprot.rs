//! Loop rotation (LLVM's `loop-rotate`) on CLIF. A loop header that only
//! tests the exit condition is copied into the latch, so each iteration ends
//! in one `brif` back to the body instead of `jump header` + `brif`. The
//! original header stays as the entry guard. Values of the header used past
//! it become block parameters of its two successors (each must have the
//! header as its only predecessor), fed by the header and by the copy.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::CondCode;
use cranelift_codegen::ir::{Block, BlockArg, BlockCall, Function, Inst, InstructionData, Opcode, Value, ValueDef};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_INSTS: usize = 8;
const MAX_ROTATIONS: usize = 256;
/// Loop blocks walked to find calls before a multi-latch rotation.
const MAX_BODY_WALK: usize = 256;

/// The two header-chain rules, which the pipeline decides per target
/// (`PLIRON_LOOPROT_XPRED` / `PLIRON_LOOPROT_SUCCSINK`, `=1` any target,
/// `_A64=1` aarch64): see `rotate` and `sink_to_succ`.
#[derive(Clone, Copy, Default)]
pub struct Chain {
    pub xpred: bool,
    pub succsink: bool,
}

impl Chain {
    /// The knobs as set (`=1`; filetests and `run_with`).
    pub fn from_env() -> Self {
        Chain {
            xpred: pliron_cfg::env_is("PLIRON_LOOPROT_XPRED", "1"),
            succsink: pliron_cfg::env_is("PLIRON_LOOPROT_SUCCSINK", "1"),
        }
    }
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    derived: &mut VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    chain: Chain,
) -> usize {
    run_chain(
        func,
        an,
        derived,
        pliron_cfg::env_is("PLIRON_LOOPROT_SINK", "1"),
        prof,
        chain,
    )
}

/// `run` with the latch sink (`sink_to_latch`) chosen by the caller
/// (`PLIRON_LOOPROT_SINK`, default on, in the pipeline; filetests pass
/// it directly).
pub fn run_with(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    derived: &mut VMap<Value>,
    sink: bool,
    prof: &FxHashMap<Block, u64>,
) -> usize {
    run_chain(func, an, derived, sink, prof, Chain::from_env())
}

fn run_chain(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    derived: &mut VMap<Value>,
    sink: bool,
    prof: &FxHashMap<Block, u64>,
    chain: Chain,
) -> usize {
    // Each block is evaluated once, in layout order: re-scanning let cloned
    // headers created by earlier rotations starve late-layout loops (e.g.
    // bcheck clones appended at the end) of the rotation budget.
    // `PLIRON_LOOPROT_COLD` (opt-in): skip loops a cold mark or a zero
    // PGO count flags — rotating them duplicates the exit test for a
    // path that never runs hot.
    // `PLIRON_COLDMARK=1` turns it on too: the marks then cover panic paths.
    let cold = pliron_cfg::env_is("PLIRON_LOOPROT_COLD", "1") || pliron_cfg::env_is("PLIRON_COLDMARK", "1");
    let reducible = crate::jumpthread::keep_reducible();
    let merge = pliron_cfg::env_is("PLIRON_LOOPROT_MERGE", "1");
    // Rotating the exit-test header makes the first body block the loop's
    // new header. That block often ends in a data exit (a digit-validity or
    // overflow test), and rotating it too repeats the transform down the
    // body: every block of the first iteration is copied once ahead of the
    // residual loop. LLVM rotates the loop once and shares the body. Track
    // the direct members of each rotated loop and leave them unrotated for
    // the pipeline; nested loops keep their own innermost loop and
    // remain candidates (`PLIRON_LOOPROT_ONCE=0` restores the cascade).
    let once = pliron_cfg::env_is("PLIRON_LOOPROT_ONCE", "1");
    let succsink = chain.succsink;
    let mut n = 0;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for h in blocks {
        if n >= MAX_ROTATIONS {
            break;
        }
        if once && an.looprot_body.contains(&h) {
            continue;
        }
        if cold && (func.layout.is_cold(h) || prof.get(&h) == Some(&0)) {
            continue;
        }
        // Layout-only checks run before the `cfg_dt` borrow: after a
        // rotation the analysis is stale, so every later block that
        // fails here would otherwise pay a cfg/domtree rebuild just to
        // bail on its own shape.
        let Some((t, s1, s2)) = rotatable_pre(func, h) else {
            continue;
        };
        if merge && merge_latches(func, an, h) {
            an.invalidate(func);
        }
        let ok = {
            let (cfg, domtree) = an.cfg_dt(func);
            if !rotatable(func, cfg, domtree, h, t, s1, s2) {
                None
            } else {
                // `PLIRON_REDUCIBLE`: the latch takes a copy of `h`'s
                // `brif`; refuse when one of its edges would be a loop
                // side entrance (see `jumpthread::side_enters`). The loop
                // analysis also names the direct body blocks: rotating one
                // of them after rotating `h` is the first-iteration-copy
                // cascade above.
                let ls: Vec<Block> = cfg
                    .pred_iter(h)
                    .filter(|p| domtree.block_dominates(h, p.block))
                    .map(|p| p.block)
                    .collect();
                let mut la = LoopAnalysis::new();
                la.compute(func, cfg, domtree);
                let lp = la.is_loop_header(h);
                // Both arms inside the loop (the header is a dispatch,
                // not an exit test): after the copy the loop is
                // entered at `s1` from `h` and at `s2` from `h` as
                // well — two entries, no header (regex-syntax's
                // `escape_into`). One arm must leave the loop.
                let both_in = lp.is_some_and(|lh| {
                    la.is_in_loop(s1, lh) && la.is_in_loop(s2, lh)
                });
                let shape_ok = !reducible
                    || (!both_in && !ls.iter().any(|&l| crate::jumpthread::side_enters(func, &la, l, h)));
                if !shape_ok {
                    None
                } else {
                    let members = lp.map(|lp| {
                        func.layout
                            .blocks()
                            .filter(|&b| la.innermost_loop(b) == Some(lp))
                            .collect::<Vec<_>>()
                    });
                    Some(members)
                }
            }
        };
        if let Some(members) = ok {
            // The header's own increments move to the latch first, so
            // the rotated loop carries one index (`PLIRON_LOOPROT_SINK=0`
            // disables).
            if sink && sink_to_latch(func, an, h) > 0 {
                an.invalidate(func);
            }
            if succsink && sink_to_succ(func, an, h) > 0 {
                an.invalidate(func);
            }
            let u = an.uses(func);
            let (cfg, domtree) = an.cfg_dt(func);
            if rotate(func, cfg, domtree, h, derived, &u, chain.xpred) {
                n += 1;
                if once && let Some(members) = members {
                    an.looprot_body.extend(members);
                }
                // Edge splits/clones rewired the CFG — the next candidate's
                // reads must see the new shape.
                an.invalidate(func);
            }
        }
    }
    n
}

/// Give a loop with several back edges one latch (LLVM's loop-simplify
/// does the same): a fresh block takes every back edge and jumps to
/// the header (`PLIRON_LOOPROT_MERGE=1`, opt-in).
///
/// Shape: a header that only tests the exit, and a body that reaches
/// it from several places — a `match` whose arms each `continue`:
///
/// ```text
/// h(p):  brif p == end, exit, body
/// arm1:  ... jump h(p + 8)
/// arm2:  ... jump h(p + 8)
/// ```
///
/// Rotation wants one latch to copy the test into and refused these,
/// so every trip ended in `b h` and ran the top test: regex's
/// `Fsm::exec_byte` walks the current NFA states that way
/// (`dfa.rs:959`, `tests/parity/prog_loop.rs`: 16 instructions for an
/// instruction that is skipped, 12 in LLVM's rotated loop). With one
/// latch the rotated test sits there once.
///
/// Opt-in: exact counts are mixed (2026-11-13, second round:
/// rust-html-rewriter -0.39M, rust-json -0.17M, rust-protobuf -0.03M,
/// but pulldown-cmark +0.78M, regex +0.25M, blind-sig +0.29M). The two
/// effects first blamed are fixed and the repro runs 11 instructions
/// for a skipped state: the end pointer stays ahead of the loop
/// (`PLIRON_ELABKEEP`, vendored elaborator) and the cursor is stepped
/// next to its load (`bumpedge`); `webmerge` no longer re-extends a
/// `u32` loop variable in the header (`PLIRON_WM_WIDE`, regex's
/// `follow_epsilons` +0.44M). What is left is the allocator: values
/// live through the merged latch get a different register in it than
/// in the body, and the back edge becomes a rotation
/// (pulldown-cmark's `scanners::unescape`: `mov x23, x28; mov x25,
/// x22; mov x1, x19; mov x22, x25; mov x28, x23` every trip, +17%).
/// `PLIRON_RA2_XBLOCK=1` does not remove the pairs.
///
/// Is the multi-latch loop's carried state cheap to merge? The merged
/// latch is another join for every header parameter. When the arms pass
/// different arbitrary values in several slots, regalloc has to resolve
/// that parallel move through a block whose only purpose is the join;
/// pulldown-cmark's `unescape` pays a register rotation per trip. Scan
/// loops are different: most slots pass the same value on every arm, and
/// the slots that differ are the cursor/count recurrence itself — either
/// carried unchanged or stepped by a constant. Those phis coalesce back
/// into the recurrence, so removing the unconditional back-edge jump is
/// not bought with a rotation.
///
/// The test is deliberately syntactic and conservative: a differing slot
/// must be `param` or `param +/- K` on *every* back edge. Anything else
/// (a data-dependent carry, a call result, a variable-width increment)
/// leaves the loop unmerged. `PLIRON_LOOPROT_MERGE_BROAD=1` restores the
/// unfiltered transform for measurements.
fn merge_scan_shape(func: &Function, h: Block, latches: &[(Block, Inst)]) -> bool {
    let pool = &func.dfg.value_lists;
    let hparams = func.dfg.block_params(h);
    let mut edge_args: Vec<Vec<Value>> = Vec::with_capacity(latches.len());
    for &(_, i) in latches {
        let arm = match &func.dfg.insts[i] {
            InstructionData::Jump { destination, .. } if destination.block(pool) == h => Some(destination),
            InstructionData::Brif { blocks, .. } => blocks.iter().find(|bc| bc.block(pool) == h),
            _ => None,
        };
        let Some(arm) = arm else { return false };
        let args: Option<Vec<Value>> = arm
            .args(pool)
            .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
            .collect();
        let Some(args) = args else { return false };
        if args.len() != hparams.len() {
            return false;
        }
        edge_args.push(args);
    }

    for (slot, &hp) in hparams.iter().enumerate() {
        let hp = func.dfg.resolve_aliases(hp);
        let vals: Vec<Value> = edge_args.iter().map(|args| args[slot]).collect();
        if vals.iter().all(|&v| v == vals[0]) {
            continue;
        }
        let simple = vals.iter().all(|&v| {
            if v == hp {
                return true;
            }
            let Some(di) = func.dfg.value_def(v).inst() else {
                return false;
            };
            crate::rebase::const_add(func, di).is_some_and(|(base, _)| {
                func.dfg.resolve_aliases(base) == hp
            })
        });
        if !simple {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::looprot", "merge_latches {h}: bail carried state slot{slot}")
            };
            return false;
        }
    }
    true
}

/// Only when every back edge is a `jump`, or one arm of a `brif`, at
/// the end of its block with plain value arguments. Returns whether
/// the CFG changed.
fn merge_latches(func: &mut Function, an: &mut crate::pipeline::Analysis, h: Block) -> bool {
    let latches: Vec<(Block, Inst)> = {
        let (cfg, domtree) = an.cfg_dt(func);
        if !domtree.is_reachable(h) {
            return false;
        }
        cfg.pred_iter(h)
            .filter(|p| domtree.block_dominates(h, p.block))
            .map(|p| (p.block, p.inst))
            .collect()
    };
    if latches.len() < 2 || latches.len() > 16 {
        if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::looprot", "merge_latches {h}: bail nlatches {}", latches.len()) };
        return false;
    }
    let pool = &func.dfg.value_lists;
    for &(b, i) in &latches {
        if func.layout.last_inst(b) != Some(i) {
            if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::looprot", "merge_latches {h}: bail last_inst {b}") };
            return false;
        }
        let arms: Vec<&BlockCall> = match &func.dfg.insts[i] {
            InstructionData::Jump { destination, .. } => vec![destination],
            InstructionData::Brif { blocks, .. } => blocks.iter().filter(|bc| bc.block(pool) == h).collect(),
            _ => {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::looprot", "merge_latches {h}: bail terminator {b}") };
                return false;
            }
        };
        if arms.len() != 1 || arms[0].args(pool).any(|a| !matches!(a, BlockArg::Value(_))) {
            if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::looprot", "merge_latches {h}: bail arms {b}") };
            return false;
        }
    }
    if !pliron_cfg::env_is("PLIRON_LOOPROT_MERGE_BROAD", "1") && !merge_scan_shape(func, h, &latches) {
        return false;
    }
    if !pliron_cfg::bisect("looprot") {
        return false;
    }
    let l = func.dfg.make_block();
    // After the last latch in layout order, so the loop stays contiguous.
    let last = func
        .layout
        .blocks()
        .filter(|b| latches.iter().any(|(lb, _)| lb == b))
        .last()
        .unwrap();
    func.layout.insert_block_after(l, last);
    let tys: Vec<_> = func.dfg.block_params(h).iter().map(|&p| func.dfg.value_type(p)).collect();
    let lp: Vec<BlockArg> = tys.iter().map(|&ty| BlockArg::Value(func.dfg.append_block_param(l, ty))).collect();
    for &(_, i) in &latches {
        let dfg = &mut func.dfg;
        for bc in dfg.insts[i].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
            if bc.block(&dfg.value_lists) == h {
                let args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
                *bc = BlockCall::new(l, args.into_iter(), &mut dfg.value_lists);
            }
        }
    }
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::InstBuilder;
    FuncCursor::new(func).at_bottom(l).ins().jump(h, &lp);
    true
}

/// Header instructions whose results are used only by the latch's
/// terminator (the index increment feeding the back edge's args) move
/// to the latch, right before that terminator. Rotation then copies
/// only the test: without this the increment is a header value used
/// past the header, becomes a successor param, and the rotated loop
/// carries both `i` and `i + 1` (a `mov` per iteration). Operands are
/// header-dominated, so the move keeps SSA order; only side-effect-free,
/// non-trapping instructions qualify.
fn sink_to_latch(func: &mut Function, an: &mut crate::pipeline::Analysis, h: Block) -> usize {
    let (lb, li) = {
        let (cfg, domtree) = an.cfg_dt(func);
        let Some(l) = cfg.pred_iter(h).find(|p| domtree.block_dominates(h, p.block)) else {
            return 0;
        };
        (l.block, l.inst)
    };
    if lb == h {
        return 0;
    }
    // Backwards over the header: an instruction moves when every use is
    // the latch terminator or an instruction already moving (the `iconst
    // 1` feeding the increment goes with it, instead of becoming a
    // carried param). Re-inserted in header order before the terminator.
    let mut moving: FxHashSet<Inst> = FxHashSet::default();
    {
        let u = an.uses(func);
        let insts: Vec<Inst> = func.layout.block_insts(h).collect();
        for &i in insts.iter().rev() {
            let op = func.dfg.insts[i].opcode();
            if op.is_branch()
                || op.is_terminator()
                || op.is_call()
                || op.can_load()
                || op.can_store()
                || op.can_trap()
                || op.other_side_effects()
            {
                continue;
            }
            let rs = func.dfg.inst_results(i);
            if rs.is_empty()
                || rs.iter().any(|&r| {
                    let s = u.sites(r);
                    s.is_empty() || s.iter().any(|&(b, j)| !((b == lb && j == li) || moving.contains(&j)))
                })
            {
                continue;
            }
            moving.insert(i);
        }
    }
    let moves: Vec<Inst> = func.layout.block_insts(h).filter(|i| moving.contains(i)).collect();
    for &i in &moves {
        func.layout.remove_inst(i);
        func.layout.insert_inst(i, li);
    }
    moves.len()
}

/// `PLIRON_LOOPROT_SUCCSINK` (default on for aarch64): before rotating, a pure header
/// instruction whose every use lies in the region of one successor that
/// only `h` enters moves to the top of that successor. Left in `h`, the
/// rotation makes it a carried parameter recomputed in every latch copy:
/// the slice offset `s = i * 4` behind `&src[s..s + 4]` became a param that
/// `rangechk` no longer reads as a multiple of 4, and the two-compare check
/// stayed (`filter_symmetric_row`).
fn sink_to_succ(func: &mut Function, an: &mut crate::pipeline::Analysis, h: Block) -> usize {
    let Some(t) = func.layout.last_inst(h) else {
        return 0;
    };
    let InstructionData::Brif { blocks, .. } = &func.dfg.insts[t] else {
        return 0;
    };
    let pool = &func.dfg.value_lists;
    let succ = [blocks[0].block(pool), blocks[1].block(pool)];
    let mut moving: FxHashMap<Inst, usize> = FxHashMap::default();
    {
        let u = an.uses(func);
        let (cfg, domtree) = an.cfg_dt(func);
        // One latch only: a multi-latch loop rotates only when its header
        // has no live-out work (see `rotate`), and sinking that work would
        // lift the guard (core's `Decimal` shift loops: std weighted +4.7k
        // in each `f32`/`f64` `FromStr`).
        if cfg.pred_iter(h).filter(|p| domtree.block_dominates(h, p.block)).count() != 1 {
            return 0;
        }
        // Only a successor with `h` as its single predecessor (once, not
        // both `brif` arms) can take the instruction at its top.
        let sole: [bool; 2] = [0, 1].map(|s| {
            succ[s] != h
                && succ[0] != succ[1]
                && cfg.pred_iter(succ[s]).count() == 1
                && func.dfg.block_params(succ[s]).is_empty()
        });
        if !sole[0] && !sole[1] {
            return 0;
        }
        // Only toward a successor that also leads into the other one (the
        // cross-predecessor exit `PLIRON_LOOPROT_XPRED` rotates around): a
        // loop that rotates anyway gets nothing from the move, and moved
        // operands' longer lifetimes cost spills in brotli's literal-cost
        // and zopfli loops (rust-compression +0.33%, then +0.15% with any
        // multi-predecessor exit).
        let sole: [bool; 2] = [0, 1].map(|s| {
            sole[s] && cfg.pred_iter(succ[1 - s]).any(|p| p.block != h && domtree.block_dominates(succ[s], p.block))
        });
        if !sole[0] && !sole[1] {
            return 0;
        }
        // What the back edge carries: the latch's arguments to `h`. The
        // iterator advance (`i + 1`, a zip's `select`s, which are refused
        // below) stays in `h`, where the rotation turns it into the latch
        // copy's next state; num-bigint-dig's `montgomery` limb loop lost
        // its post-incremented pointer when it moved (blind-sig +28%).
        let carried: FxHashSet<Value> = {
            let l = cfg.pred_iter(h).find(|p| domtree.block_dominates(h, p.block)).unwrap();
            func.dfg.inst_values(l.inst).map(|v| func.dfg.resolve_aliases(v)).collect()
        };
        let insts: Vec<Inst> = func.layout.block_insts(h).collect();
        for &i in insts.iter().rev() {
            let op = func.dfg.insts[i].opcode();
            if op.is_branch()
                || op.is_terminator()
                || op.is_call()
                || op.can_load()
                || op.can_store()
                || op.can_trap()
                || op.other_side_effects()
                || op == Opcode::Select
            {
                continue;
            }
            let rs = func.dfg.inst_results(i);
            if rs.is_empty() || rs.iter().any(|r| carried.contains(&func.dfg.resolve_aliases(*r))) {
                continue;
            }
            // The side every use is on: a use in a moving instruction counts
            // as that instruction's side, any other use must be in a block
            // `succ[s]` dominates (not `h`, not the terminator).
            let mut side: Option<usize> = None;
            let mut ok = true;
            'r: for &r in rs {
                let s = u.sites(r);
                if s.is_empty() {
                    ok = false;
                    break;
                }
                for &(b, j) in s {
                    let js = if let Some(&k) = moving.get(&j) {
                        Some(k)
                    } else if b == h {
                        None
                    } else {
                        (0..2).find(|&k| sole[k] && domtree.block_dominates(succ[k], b))
                    };
                    match (js, side) {
                        (None, _) => {
                            ok = false;
                            break 'r;
                        }
                        (Some(k), None) => side = Some(k),
                        (Some(k), Some(s0)) if k != s0 => {
                            ok = false;
                            break 'r;
                        }
                        _ => {}
                    }
                }
            }
            if ok && let Some(k) = side {
                moving.insert(i, k);
            }
        }
    }
    if moving.is_empty() {
        return 0;
    }
    // Each goes before the successor's original first instruction, so the
    // moved ones keep their header order.
    let anchor = succ.map(|s| func.layout.first_inst(s));
    let moves: Vec<Inst> = func.layout.block_insts(h).filter(|i| moving.contains_key(i)).collect();
    for &i in &moves {
        let k = moving[&i];
        if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::looprot", tracing::Level::DEBUG) {
            tracing::debug!(target: "pliron::looprot", "looprot {h}: succsink to {}: {}", succ[k], func.dfg.display_inst(i));
        }
        func.layout.remove_inst(i);
        match anchor[k] {
            Some(f) => func.layout.insert_inst(i, f),
            None => func.layout.append_inst(i, succ[k]),
        }
    }
    moves.len()
}

/// The `rotatable` checks that need only the layout and inst data —
/// run before the cfg/domtree borrow so a rotation's stale-analysis
/// rebuild isn't paid per non-candidate. Returns `(terminator, succ1,
/// succ2)` on pass.
fn rotatable_pre(func: &Function, h: Block) -> Option<(Inst, Block, Block)> {
    if Some(h) == func.layout.entry_block() {
        return None;
    }
    let t = func.layout.last_inst(h)?;
    let InstructionData::Brif { blocks, .. } = &func.dfg.insts[t] else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let (s1, s2) = (blocks[0].block(pool), blocks[1].block(pool));
    if s1 == h || s2 == h || s1 == s2 {
        return None;
    }
    if blocks
        .iter()
        .any(|b| b.args(pool).any(|a| !matches!(a, BlockArg::Value(_))))
    {
        return None;
    }
    let mut k = 0;
    for i in func.layout.block_insts(h) {
        if i == t {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        if op.is_call() || op.is_branch() || op.is_terminator() {
            return None;
        }
        k += 1;
    }
    if k > MAX_INSTS {
        return None;
    }
    Some((t, s1, s2))
}

/// Header `h` with one latch ending in `jump h`, a small call-free body and a
/// `brif` to two blocks that only `h` reaches. `t`/`s1`/`s2` come from
/// `rotatable_pre`.
fn rotatable(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    h: Block,
    _t: Inst,
    s1: Block,
    s2: Block,
) -> bool {
    let dbg = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::looprot", tracing::Level::DEBUG);
    macro_rules! bail {
        ($($t:tt)*) => {{
            if dbg {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::looprot", "looprot {h}: bail {}", format_args!($($t)*)) };
            }
            return false;
        }};
    }
    if !domtree.is_reachable(h) {
        bail!("unreachable");
    }
    let pool = &func.dfg.value_lists;
    // A multi-pred successor is fine as long as no `h`-defined value is live
    // into its region (`rotate` appends params for those, which other preds
    // couldn't supply); checked there once `need` is known.

    let latches: Vec<_> = cfg
        .pred_iter(h)
        .filter(|p| domtree.block_dominates(h, p.block))
        .collect();
    // `PLIRON_LOOPROT_MULTI=<k>` (opt-in): up to `k` latches, each taking
    // its own copy of the test (see `rotate`).
    if latches.is_empty() || latches.len() > multi_max().max(1) {
        bail!("latches {:?}", latches);
    }
    // Several latches: call-free loops only. A call pins values in
    // callee-saved registers, and a test copied into every latch keeps its
    // operands live across it: aho-corasick's DFA loop (`leftmost_find_at`,
    // a prefilter call inside) lost its end bound's register (+49k
    // executed, regex +0.09%). The body: blocks reaching a latch without
    // passing `h`, at most `MAX_BODY_WALK`.
    if latches.len() > 1 {
        let mut stack: Vec<Block> = latches.iter().map(|l| l.block).collect();
        let mut body: FxHashSet<Block> = stack.iter().copied().collect();
        while let Some(b) = stack.pop() {
            if b == h {
                continue;
            }
            if body.len() > MAX_BODY_WALK {
                bail!("multi-latch body over {MAX_BODY_WALK} blocks");
            }
            if func.layout.block_insts(b).any(|i| func.dfg.insts[i].opcode().is_call()) {
                bail!("multi-latch loop with a call in {b}");
            }
            for p in cfg.pred_iter(b) {
                if p.block != h && domtree.block_dominates(h, p.block) && body.insert(p.block) {
                    stack.push(p.block);
                }
            }
        }
    }
    // A block with two edges back to `h` (both `brif` arms) would need two
    // copies in one block.
    let mut seen = FxHashSet::default();
    for l in &latches {
        if !seen.insert(l.block) {
            bail!("latch {} twice", l.block);
        }
        if func.layout.last_inst(l.block) != Some(l.inst) {
            bail!("latch not last inst");
        }
        // The back-edge is either `jump h(args)` or one arm of a `brif`; the
        // brif form appears in `while`-style loops where the body ends in a
        // conditional continue (e.g. hash-table probing's `while mask != 0`).
        match &func.dfg.insts[l.inst] {
            InstructionData::Jump { destination, .. } => {
                if destination
                    .args(pool)
                    .any(|a| !matches!(a, BlockArg::Value(_)))
                {
                    return false;
                }
            }
            InstructionData::Brif { blocks, .. } => {
                let arms: Vec<_> = blocks.iter().filter(|b| b.block(pool) == h).collect();
                if arms.len() != 1 || arms[0].args(pool).any(|a| !matches!(a, BlockArg::Value(_))) {
                    bail!("brif latch arms");
                }
            }
            _ => bail!("latch terminator"),
        }
    }
    if dbg {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::looprot", "looprot {h}: rotatable s1={s1} s2={s2} latches={}", latches.len())
        };
    }
    true
}

/// `PLIRON_LOOPROT_MULTI`: the most latches a rotated loop may have (each
/// gets a copy of the header's test). Default 4 (`DEFAULT_VALUES`); `1`:
/// one.
fn multi_max() -> usize {
    pliron_cfg::env_get("PLIRON_LOOPROT_MULTI").and_then(|v| v.parse().ok()).unwrap_or(1)
}

/// A header-computed value cheap enough to reproduce in every latch of a
/// multi-latch rotation: a constant, or the loop cursor's constant-step
/// recurrence (`cursor +/- K`). Anything larger can carry real loop state
/// through successor params and is left unrotated.
fn cheap_multi_liveout(func: &Function, h: Block, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let Some(i) = func.dfg.value_def(v).inst() else {
        return false;
    };
    if func.layout.inst_block(i) != Some(h) {
        return false;
    }
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, .. } => true,
        InstructionData::Binary { opcode: op @ (Opcode::Iadd | Opcode::Isub), args } => {
            let hparam = |x: Value| {
                matches!(func.dfg.value_def(func.dfg.resolve_aliases(x)), cranelift_codegen::ir::ValueDef::Param(b, _) if b == h)
            };
            let konst = |x: Value| {
                func.dfg
                    .value_def(func.dfg.resolve_aliases(x))
                    .inst()
                    .is_some_and(|d| matches!(func.dfg.insts[d], InstructionData::UnaryImm { opcode: Opcode::Iconst, .. }))
            };
            (hparam(args[0]) && konst(args[1])) || (op == Opcode::Iadd && hparam(args[1]) && konst(args[0]))
        }
        _ => false,
    }
}

/// A header live-out whose uses all sit in the successor blocks
/// themselves and are consumed there, rather than being forwarded onward
/// as edge arguments. Multi-latch rotation copies the header into mutually
/// exclusive latches, so the dynamic computation count is unchanged; the
/// cost to avoid is a long successor-param live range merged across latch
/// copies. An edge-local value dies before it can create that pressure
/// (`arrayvec`'s per-object length load is consumed by the slice-end
/// computation in the body successor).
fn edge_local_multi_liveout(
    func: &Function,
    domtree: &DominatorTree,
    h: Block,
    succ: [Block; 2],
    v: Value,
    useidx: &crate::uses::Uses,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let mut any = false;
    for &(b, i) in useidx.sites(v) {
        if b == h || !domtree.is_reachable(b) {
            continue;
        }
        if !succ.contains(&b) {
            return false;
        }
        if Some(i) == func.layout.last_inst(b) {
            match func.dfg.insts[i] {
                // A jump carries every use onward. A brif may consume its
                // condition here, but any use in a destination's arguments
                // forwards the value past the successor.
                InstructionData::Jump { .. } => return false,
                InstructionData::Brif { .. } => {
                    if func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .flat_map(|bc| bc.args(&func.dfg.value_lists))
                        .any(|a| matches!(a, BlockArg::Value(x) if func.dfg.resolve_aliases(x) == v))
                    {
                        return false;
                    }
                }
                // Returns/calls consume the value in this block. Other
                // terminators are too unusual to treat as a cheap shape.
                _ if func.dfg.insts[i].opcode().is_return() || func.dfg.insts[i].opcode().is_call() => {}
                _ => return false,
            }
        }
        any = true;
    }
    any
}

fn resolved_args(func: &Function, i: Inst) -> Vec<Value> {
    func.dfg
        .inst_values(i)
        .map(|v| func.dfg.resolve_aliases(v))
        .collect()
}

fn rotate(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    h: Block,
    derived: &mut VMap<Value>,
    useidx: &crate::uses::Uses,
    xpred: bool,
) -> bool {
    let t = func.layout.last_inst(h).unwrap();
    let InstructionData::Brif { blocks, .. } = func.dfg.insts[t] else {
        unreachable!()
    };
    let succ = [
        blocks[0].block(&func.dfg.value_lists),
        blocks[1].block(&func.dfg.value_lists),
    ];
    let ls: Vec<_> = cfg
        .pred_iter(h)
        .filter(|p| domtree.block_dominates(h, p.block))
        .collect();

    // Values defined in `h`, and which successor region uses each one outside `h`.
    let mut defs: Vec<Value> = func.dfg.block_params(h).to_vec();
    for i in func.layout.block_insts(h) {
        defs.extend_from_slice(func.dfg.inst_results(i));
    }
    let rdefs: Vec<Value> = defs.iter().map(|&v| func.dfg.resolve_aliases(v)).collect();
    let mut need = [FxHashSet::<Value>::default(), FxHashSet::default()];
    let mut users: Vec<(Inst, usize)> = Vec::new();
    let mut seen_user: FxHashSet<Inst> = FxHashSet::default();
    let mut side_cache: FxHashMap<Block, Option<usize>> = FxHashMap::default();
    for &d in &rdefs {
        for &(b, i) in useidx.sites(d) {
            if b == h || !domtree.is_reachable(b) {
                continue;
            }
            let side = *side_cache
                .entry(b)
                .or_insert_with(|| succ.iter().position(|&s| domtree.block_dominates(s, b)));
            let Some(side) = side else {
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::looprot", tracing::Level::DEBUG)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::looprot", "looprot {h}: bail side-none blk{b} used {d}")
                    };
                }
                return false;
            };
            need[side].insert(d);
            if seen_user.insert(i) {
                users.push((i, side));
            }
        }
    }

    // Several latches (`PLIRON_LOOPROT_MULTI`): only a header that is the
    // exit test. A value it computes and the loop reads past it becomes a
    // successor parameter merged across every latch copy. That is a bad
    // trade for arbitrary header work (brotli's `is_mostly_utf8` keeps its
    // accumulator `size_utf8 += n` there: compression +0.49%), but the
    // common scan-loop step is different: `cursor + K` and its constant are
    // one cheap recurrence computation, exactly one latch executes per
    // trip, and rotation removes the unconditional back-edge jump. Allow
    // only that rematerializable recurrence shape.
    if ls.len() > 1 {
        let params: FxHashSet<Value> = func.dfg.block_params(h).iter().map(|&v| func.dfg.resolve_aliases(v)).collect();
        let edge_local = pliron_cfg::env_is("PLIRON_LOOPROT_EDGELOCAL", "1");
        if need.iter().flatten().any(|v| {
            !params.contains(v)
                && !cheap_multi_liveout(func, h, *v)
                && !(edge_local && edge_local_multi_liveout(func, domtree, h, succ, *v, useidx))
        }) {
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::looprot", tracing::Level::DEBUG) {
                tracing::debug!(target: "pliron::looprot", "looprot {h}: bail multi-latch header value live out");
            }
            return false;
        }
    }

    // A `brif` latch keeps its non-`h` arm: when that arm points at a
    // successor it stays an edge after rotation and must also provide the
    // new params. On a live arm the right value is the variable's *current*
    // value there, which the latch already passes iff the header's own arm
    // feeds the def into an existing successor param (a peeled exit keeps
    // `i` and `i + 1` on its two arms — the next-iteration args the latch
    // passes `h` are NOT the exit value). A provably dead arm (constant
    // `brif` selecting the `h` arm) takes the def itself — it dominates the
    // latch, so it is always well-formed and never observed.
    let mut residual: [Vec<(Inst, bool)>; 2] = [Vec::new(), Vec::new()];
    for l in &ls {
        if let InstructionData::Brif { arg, blocks, .. } = &func.dfg.insts[l.inst] {
            let live_arm = func.dfg.resolved_value_def(*arg).inst().and_then(|d| {
                match &func.dfg.insts[d] {
                    InstructionData::UnaryImm { imm, .. } => Some(if imm.bits() != 0 { 0 } else { 1 }),
                    _ => None,
                }
            });
            for (ai, b) in blocks.iter().enumerate() {
                let bb = b.block(&func.dfg.value_lists);
                for side in 0..2 {
                    if bb == succ[side] {
                        residual[side].push((l.inst, live_arm.is_some_and(|a| a != ai)));
                    }
                }
            }
        }
    }
    // harm[side][v] = the index of the existing successor param that the
    // header's arm already feeds `v` into — the reuse path above.
    let mut harm = [FxHashMap::<Value, usize>::default(), FxHashMap::default()];
    for side in 0..2 {
        for (r, a) in blocks[side].args(&func.dfg.value_lists).enumerate() {
            if let BlockArg::Value(a) = a {
                harm[side].insert(func.dfg.resolve_aliases(a), r);
            }
        }
    }

    // `PLIRON_LOOPROT_XPRED` (default on for aarch64): a pred of `succ[side]` inside the
    // other successor's region, neither `h` nor a latch: the second test of
    // a header chain. `take(n)` over a slice iterator, once `jtr0` threads
    // its `Option` join, is `h: n == 0 -> E` and `succ1: p == end -> E`, both
    // to the exit `E`, which reads the loop's accumulators. Such an edge
    // passes the other region's copy of each needed value: every path from
    // the last entry into `succ[other]` to the pred runs no copy of `h` (a
    // path through a latch copy re-enters `succ[0]` or `succ[1]`, and one
    // into `succ[side]` would reach the pred around `succ[other]`), so the
    // value that region's param holds is the current one. The other region
    // gets a param for each need the edge cannot reuse a slot for.
    let mut cross: [Vec<Inst>; 2] = [Vec::new(), Vec::new()];
    if xpred {
        for side in 0..2 {
            let other = 1 - side;
            for p in cfg.pred_iter(succ[side]) {
                if p.block == h
                    || ls.iter().any(|l| l.block == p.block)
                    || !domtree.is_reachable(p.block)
                    || !domtree.block_dominates(succ[other], p.block)
                    || !matches!(
                        func.dfg.insts[p.inst],
                        InstructionData::Jump { .. } | InstructionData::Brif { .. }
                    )
                {
                    continue;
                }
                if !cross[side].contains(&p.inst) {
                    cross[side].push(p.inst);
                }
            }
        }
        // A need moved into `need[other]` may in turn have to reach the
        // other side's cross preds: at most a few rounds (two sides).
        let mut changed = true;
        while changed {
            changed = false;
            for side in 0..2 {
                if cross[side].is_empty() {
                    continue;
                }
                let add: Vec<Value> =
                    need[side].iter().copied().filter(|v| !harm[side].contains_key(v)).collect();
                for v in add {
                    changed |= need[1 - side].insert(v);
                }
            }
        }
    }

    // Every non-`h` edge into `succ[side]` survives rotation: latch
    // clones carry each `v` by construction (they clone `h`'s arm), a
    // dead residual `brif` arm takes an appended arg, and anything else —
    // a live residual arm or an outside pred — keeps its own args, so it
    // can only keep a slot whose arg is already `v`. An outside edge
    // passing `i + 1` where the exit reads `i` (fuzz seed 20107 ran
    // forever) is a wrong value a `harm` hit alone cannot see.
    for side in 0..2 {
        if need[side].is_empty() {
            continue;
        }
        // `v` feeds an existing slot `r`: the edge must already pass `v`
        // there; `v` becomes an appended param: only a latch clone or a
        // dead residual arm can feed it — the edge fails either way.
        let arm_ok = |b: &BlockCall| {
            need[side].iter().all(|&v| match harm[side].get(&v) {
                Some(&r) => b.args(&func.dfg.value_lists).nth(r).is_some_and(
                    |a| matches!(a, BlockArg::Value(x) if func.dfg.resolve_aliases(x) == func.dfg.resolve_aliases(v)),
                ),
                None => false,
            })
        };
        let res_ok = residual[side].iter().all(|&(li, dead)| {
            if dead {
                return true;
            }
            let InstructionData::Brif { blocks, .. } = &func.dfg.insts[li] else {
                return false;
            };
            blocks
                .iter()
                .filter(|b| b.block(&func.dfg.value_lists) == succ[side])
                .all(arm_ok)
        });
        let preds_ok = res_ok
            && cfg.pred_iter(succ[side]).all(|p| {
                if p.block == h || ls.iter().any(|l| l.block == p.block) {
                    return true;
                }
                // A cross pred takes an appended arg for a new param; a
                // reused slot must already carry `v` (its use in the pred's
                // branch is then rewritten to the other region's copy).
                if cross[side].contains(&p.inst) {
                    return func.dfg.insts[p.inst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .filter(|b| b.block(&func.dfg.value_lists) == succ[side])
                        .all(|b| {
                            need[side].iter().all(|&v| match harm[side].get(&v) {
                                Some(&r) => b.args(&func.dfg.value_lists).nth(r).is_some_and(|a| {
                                    matches!(a, BlockArg::Value(x)
                                        if func.dfg.resolve_aliases(x) == func.dfg.resolve_aliases(v))
                                }),
                                None => true,
                            })
                        });
                }
                func.dfg
                    .insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .filter(|b| b.block(&func.dfg.value_lists) == succ[side])
                    .all(arm_ok)
            });
        if !preds_ok {
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::looprot", tracing::Level::DEBUG)
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::looprot", "looprot {h}: bail multipred {:?} need {:?}",
                        succ[side], need[side]
                    )
                };
            }
            return false;
        }
    }

    // New parameters on the successors; the header passes its own values.
    // A need already carried by an existing param reuses it (the latches'
    // arms — cloned and residual alike — then carry the right values with
    // no edits at all).
    let mut repl = [FxHashMap::<Value, Value>::default(), FxHashMap::default()];
    let mut order: [Vec<Value>; 2] = [Vec::new(), Vec::new()];
    for side in 0..2 {
        let mut appended = FxHashSet::default();
        for &v in rdefs
            .iter()
            .filter(|v| need[side].contains(v) && appended.insert(*v))
        {
            if let Some(&r) = harm[side].get(&v) {
                repl[side].insert(v, func.dfg.block_params(succ[side])[r]);
                continue;
            }
            let ty = func.dfg.value_type(v);
            let p = func.dfg.append_block_param(succ[side], ty);
            repl[side].insert(v, p);
            order[side].push(v);
            let dfg = &mut func.dfg;
            if let InstructionData::Brif { blocks, .. } = &mut dfg.insts[t] {
                blocks[side].append_argument(v, &mut dfg.value_lists);
            }
        }
    }
    // Dead residual `brif`-latch arms feed appended params the def itself
    // (dominates the latch; never observed). Live arms only ever carry
    // reused needs, which need no args here — verified above.
    for side in 0..2 {
        for &(li, dead) in &residual[side] {
            for &v in &order[side] {
                if !dead {
                    continue;
                }
                let dfg = &mut func.dfg;
                let InstructionData::Brif { blocks, .. } = &mut dfg.insts[li] else {
                    unreachable!()
                };
                for b in blocks.iter_mut() {
                    if b.block(&dfg.value_lists) == succ[side] {
                        b.append_argument(v, &mut dfg.value_lists);
                    }
                }
            }
        }
    }
    // Cross preds pass the other region's copy of each appended need.
    for side in 0..2 {
        for &pi in &cross[side] {
            let vals: Vec<Value> = order[side].iter().map(|v| repl[1 - side][v]).collect();
            let dfg = &mut func.dfg;
            let mut data = dfg.insts[pi];
            for b in data.branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                if b.block(&dfg.value_lists) == succ[side] {
                    for &x in &vals {
                        b.append_argument(x, &mut dfg.value_lists);
                    }
                }
            }
            dfg.insts[pi] = data;
        }
    }
    for (i, side) in users {
        let old: Vec<Value> = func.dfg.inst_values(i).collect();
        let new: Vec<Value> = old
            .iter()
            .map(|&x| {
                let r = func.dfg.resolve_aliases(x);
                *repl[side].get(&r).unwrap_or(&x)
            })
            .collect();
        if new != old {
            func.dfg.overwrite_inst_values(i, new.into_iter());
        }
    }

    // Each latch takes its own copy of the header, in place of its back
    // edge (`PLIRON_LOOPROT_MULTI`: several latches). The successors' new
    // params are fed by the header and by every copy (the copies clone the
    // header's `brif` with the arguments appended above).
    for l in ls {
        // Copy the header into the latch, in place of its back-edge to `h`.
        let args: Vec<BlockArg> = match &func.dfg.insts[l.inst] {
            InstructionData::Jump { destination, .. } => {
                destination.args(&func.dfg.value_lists).collect()
            }
            InstructionData::Brif { blocks, .. } => blocks
                .iter()
                .find(|b| b.block(&func.dfg.value_lists) == h)
                .unwrap()
                .args(&func.dfg.value_lists)
                .collect(),
            _ => unreachable!(),
        };
        let mut map: FxHashMap<Value, Value> = FxHashMap::default();
        for (&prm, a) in func.dfg.block_params(h).to_vec().iter().zip(args) {
            let BlockArg::Value(a) = a else {
                unreachable!()
            };
            map.insert(prm, a);
        }
        // For a `brif` latch the cloned test needs its own block (`l` already ends
        // in the conditional); place it right after `l` so the loop arm falls
        // through. For a `jump` latch the clone replaces the terminator in place.
        let brif_latch = matches!(func.dfg.insts[l.inst], InstructionData::Brif { .. });
        let mut h2 = None;
        if brif_latch {
            let b = func.dfg.make_block();
            func.layout.insert_block_after(b, l.block);
            h2 = Some(b);
        }
        let body: Vec<Inst> = func.layout.block_insts(h).collect();
        let mut lt = None;
        for i in body {
            let ni = func.dfg.clone_inst(i);
            // `-g`: the copy is the same source operation.
            func.set_srcloc(ni, func.srcloc(i));
            let dfg = &mut func.dfg;
            let mut data = dfg.insts[ni];
            for d in data.branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                *d = d.deep_clone(&mut dfg.value_lists);
            }
            dfg.insts[ni] = data;
            let vals: Vec<Value> = resolved_args(func, ni)
                .into_iter()
                .map(|v| *map.get(&v).unwrap_or(&v))
                .collect();
            func.dfg.overwrite_inst_values(ni, vals.into_iter());
            let res: Vec<(Value, Value)> = func
                .dfg
                .inst_results(i)
                .iter()
                .copied()
                .zip(func.dfg.inst_results(ni).iter().copied())
                .collect();
            for &(o, nr) in &res {
                crate::jumpthread::prop_derived(&func.dfg, derived, o, nr, &map);
            }
            map.extend(res);
            match h2 {
                Some(h2) => func.layout.append_inst(ni, h2),
                None => func.layout.insert_inst(ni, l.inst),
            }
            if i == t {
                lt = Some(ni);
            }
        }
        if let Some(h2) = h2 {
            // Keep the loop arm on the fall-through (else) slot: `brif c, exit,
            // h2` emits `jcc exit` + fall-through into the cloned test.
            if let InstructionData::Brif { blocks, .. } = &func.dfg.insts[l.inst]
                && blocks[0].block(&func.dfg.value_lists) == h
            {
                if let InstructionData::Brif { arg, .. } = func.dfg.insts[l.inst]
                    && uses(func, arg) == 1
                    && let Some(ci) = func.dfg.resolved_value_def(arg).inst()
                    && let InstructionData::IntCompare { cond, .. } = &mut func.dfg.insts[ci]
                {
                    *cond = cond.complement();
                    let InstructionData::Brif { blocks, .. } = &mut func.dfg.insts[l.inst] else {
                        unreachable!()
                    };
                    blocks.swap(0, 1);
                }
            }
            let mut data = func.dfg.insts[l.inst];
            let InstructionData::Brif { blocks, .. } = &mut data else {
                unreachable!()
            };
            for b in blocks.iter_mut() {
                if b.block(&func.dfg.value_lists) == h {
                    *b = BlockCall::new(h2, std::iter::empty(), &mut func.dfg.value_lists);
                }
            }
            func.dfg.insts[l.inst] = data;
        } else {
            func.layout.remove_inst(l.inst);
        }
        // The cloned test ends each iteration; keep the loop-directed edge on
        // the taken arm so the exit can fall through — `brif c, exit, loop`
        // emits `jcc tramp; jmp tramp` where `brif !c, loop, exit` is a single
        // `jcc` back when the exit lands next in layout.
        let Some(lt) = lt else { continue };
        if succ
            .iter()
            .position(|s| domtree.block_dominates(*s, l.block))
            == Some(1)
            && let InstructionData::Brif { arg, .. } = func.dfg.insts[lt]
            && uses(func, arg) == 1
            && let Some(ci) = func.dfg.resolved_value_def(arg).inst()
            && let InstructionData::IntCompare { cond, .. } = &mut func.dfg.insts[ci]
        {
            *cond = cond.complement();
            let InstructionData::Brif { blocks, .. } = &mut func.dfg.insts[lt] else {
                unreachable!()
            };
            blocks.swap(0, 1);
        }
    }
    true
}

/// Number of times `v` is used as an operand (inst args + branch args),
/// capped at 2 — every caller tests `== 1`.
pub fn uses(func: &Function, v: Value) -> usize {
    let v = func.dfg.resolve_aliases(v);
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            n += func
                .dfg
                .inst_values(i)
                .filter(|&u| func.dfg.resolve_aliases(u) == v)
                .count();
            if n > 1 {
                return n;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two scan arms step the same cursor by a constant; one also steps the
    /// count. Every differing carried slot is recurrence-shaped, so the
    /// latches may be merged.
    const SCAN_MERGE: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iadd v0, v1
    jump block1(v0, v2)
block1(v4: i64, v5: i64):
    v6 = icmp eq v4, v3
    brif v6, block9(v5), block2
block2:
    v7 = uload8.i64 notrap v4
    v8 = icmp eq v7, v2
    brif v8, block3, block4
block3:
    v10 = iconst.i64 1
    v11 = iadd v4, v10
    jump block1(v11, v5)
block4:
    v12 = iconst.i64 1
    v13 = iadd v4, v12
    v14 = iadd v5, v12
    jump block1(v13, v14)
block9(v15: i64):
    return v15
}";

    /// The cursor is still a constant-step recurrence, but the second
    /// carried slot is arbitrary data state on one arm. Merging it creates
    /// the register-rotation join that made `unescape` slower.
    const STATE_NO_MERGE: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iadd v0, v1
    jump block1(v0, v2)
block1(v4: i64, v5: i64):
    v6 = icmp eq v4, v3
    brif v6, block9(v5), block2
block2:
    v7 = uload8.i64 notrap v4
    v8 = icmp eq v7, v2
    brif v8, block3, block4
block3:
    v10 = iconst.i64 1
    v11 = iadd v4, v10
    jump block1(v11, v5)
block4:
    v12 = iconst.i64 1
    v13 = iadd v4, v12
    v14 = iconst.i64 33
    v15 = imul v5, v14
    v16 = iadd v15, v7
    jump block1(v13, v16)
block9(v17: i64):
    return v17
}";

    fn try_merge(src: &str) -> (bool, Function) {
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let h = func.layout.blocks().nth(1).unwrap();
        let changed = merge_latches(&mut func, &mut crate::pipeline::Analysis::default(), h);
        (changed, func)
    }

    #[test]
    fn merge_latches_accepts_constant_step_scan_state() {
        let (changed, func) = try_merge(SCAN_MERGE);
        assert!(changed, "scan recurrence latches were not merged:\n{}", func.display());
    }

    #[test]
    fn merge_latches_rejects_divergent_data_state() {
        let (changed, func) = try_merge(STATE_NO_MERGE);
        assert!(!changed, "data-state latches merged despite the profitability gate:\n{}", func.display());
    }
}
