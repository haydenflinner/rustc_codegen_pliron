//! MEASUREMENT-ONLY PROBE — unsound, never ship, default off.
//!
//! `PLIRON_MUTX_FOLD=1` (and the function name must contain "montgomery"):
//! fold every `icmp uge x, 5` — the smallvec `capacity > INLINE_CAP`
//! spill test — to constant TRUE. In blind-sig's RSA workload every
//! BigUint in `montgomery` is heap-backed (n=32 digits), so the folded
//! path is the dynamically correct one and the executed-instruction
//! delta measures the upper-bound prize of control-flow specialization
//! (the guard+version fast clone) on the real benchmark.
//!
//! In general this is unsound: an inline smallvec would take the heap
//! arm. Measurement scaffolding only — the sound version needs the
//! runtime guard. Do not enable by default, do not commit into
//! DEFAULT_ON.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Function, InstBuilder, InstructionData, MemFlagsData, Opcode, Value, types};
use cranelift_codegen::loop_analysis::LoopAnalysis;

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

pub fn run(func: &mut Function, name: &str) -> usize {
    // Presence-gated (`env_set`, strict opt-in): `pass_enabled` is true
    // for unset vars in this tree's semantics, which would make the
    // unsound fold default-on — exactly the PLIRON_MUTX_PROBE landmine.
    if !pliron_cfg::env_set("PLIRON_MUTX_FOLD") || pliron_cfg::env_is("PLIRON_MUTX_FOLD", "0") {
        return 0;
    }
    // `PLIRON_MUTX_FOLD=1` gates on the name "montgomery"; any other value
    // is itself the substring (measurement flexibility, clif-check).
    let sub = match pliron_cfg::env_get("PLIRON_MUTX_FOLD") {
        Some("1") | None => "montgomery",
        Some(s) => s,
    };
    if !name.contains(sub) {
        return 0;
    }
    let mut fold = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if cond != IntCC::UnsignedGreaterThanOrEqual {
                continue;
            }
            if func.dfg.value_type(args[0]) != types::I64 {
                continue;
            }
            if iconst(func, args[1]) != Some(5) {
                continue;
            }
            fold.push(i);
        }
    }
    let n = fold.len();
    if pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::mutxfold", "mutxfold {name}: {n} spill tests folded");
    }
    for i in fold {
        let res = func.dfg.first_result(i);
        let one = {
            let mut pos = FuncCursor::new(func).at_inst(i);
            pos.ins().iconst(types::I8, 1)
        };
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(res, one);
    }
    n + hoist_probe(func)
}

/// MEASUREMENT-ONLY, unsound — second probe phase (`PLIRON_MUTX_FOLD_LD`
/// presence-gated): hoist direct constant-offset `load v0+8` / `load
/// v0+16` (the smallvec heap ptr/len field loads) out of the outermost
/// loop into its preheader, ignoring memory clobbers entirely. Simulates
/// what the guard+version fast clone makes sound: preheader field loads
/// whose values the disjointness guard pins for the whole loop. In the
/// folded (always-spilled) benchmark execution nothing in the loop writes
/// those bytes, so the run stays dynamically correct.
pub fn hoist_probe(func: &mut Function) -> usize {
    if !pliron_cfg::env_set("PLIRON_MUTX_FOLD_LD") {
        return 0;
    }
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(func, &cfg, &dt);
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let Some(&v0) = func.dfg.block_params(entry).first() else {
        return 0;
    };
    // Direct constant-offset loads off v0, per block.
    let mut direct: rustc_hash::FxHashMap<i64, Vec<(cranelift_codegen::ir::Block, cranelift_codegen::ir::Inst, Value)>> =
        rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                offset,
                ..
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let imm = i32::from(offset) as i64;
            // Immediate form `load v0+K` and the explicit-address form
            // `load (iadd v0, iconst K)` — which one survives depends on
            // where in the pipeline this runs.
            let off = if func.dfg.resolve_aliases(arg) == v0 {
                imm
            } else if imm == 0 {
                let a = func.dfg.resolve_aliases(arg);
                let Some(di) = func.dfg.value_def(a).inst() else { continue };
                let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: xy,
                } = func.dfg.insts[di]
                else {
                    continue;
                };
                let (x, y) = (
                    func.dfg.resolve_aliases(xy[0]),
                    func.dfg.resolve_aliases(xy[1]),
                );
                if x == v0 {
                    match iconst(func, y) {
                        Some(k) => k,
                        None => continue,
                    }
                } else if y == v0 {
                    match iconst(func, x) {
                        Some(k) => k,
                        None => continue,
                    }
                } else {
                    continue;
                }
            } else {
                continue;
            };
            if off != 8 && off != 16 {
                continue;
            }
            direct.entry(off).or_default().push((b, i, func.dfg.first_result(i)));
        }
    }
    if direct.is_empty() {
        return 0;
    }
    // The loops, outermost first.
    let mut n = 0;
    let loops: Vec<_> = la.loops().collect();
    for lp in loops {
        if la.loop_parent(lp).is_some() {
            continue;
        }
        let h = la.loop_header(lp);
        // Exactly one entry edge from outside the loop.
        let mut pre = None;
        for pinst in cfg.pred_iter(h) {
            let pb = func.layout.inst_block(pinst.inst).unwrap();
            if la.is_in_loop(pb, lp) {
                continue;
            }
            if pre.is_some() {
                pre = None;
                break;
            }
            pre = Some(pb);
        }
        let Some(pre) = pre else {
            continue;
        };
        let Some(term) = func.layout.last_inst(pre) else {
            continue;
        };
        for (off, list) in &direct {
            let inloop: Vec<_> = list
                .iter()
                .filter(|(b, _, _)| la.is_in_loop(*b, lp))
                .copied()
                .collect();
            if inloop.len() < 2 {
                continue;
            }
            let res = {
                let mut pos = FuncCursor::new(func).at_inst(term);
                pos.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, *off as i32)
            };
            for (_, i, resv) in inloop {
                func.dfg.clear_results(i);
                func.layout.remove_inst(i);
                func.dfg.change_to_alias(resv, res);
                n += 1;
            }
        }
    }
    n
}
