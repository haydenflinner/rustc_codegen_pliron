//! Duplicate block-param webs (`PLIRON_DUPWEB`, default off).
//!
//! Two params of one block that receive the identical SSA value on every
//! incoming edge are one value in two registers: regalloc keeps a parallel
//! copy per edge and the pair can force trampoline-shaped back edges.
//! When every edge agrees, one param is dropped: its uses rebind to the
//! other and the arg slot comes out of every edge.
//!
//! The corpus scan (2026-11-28, regex + std final clif) found this shape
//! essentially nowhere hot after webmerge — the pass exists chiefly to
//! measure. `PLIRON_DUPWEB_HACK=1` (measurement only, UNSOUND) aliases the
//! uses of any pair equal on all but `PLIRON_DUPWEB_HACK_K` (default 1)
//! edges without stripping edge slots: an upper-bound probe for what
//! merging usually-equal webs would do to the mov count, NOT a compiler
//! feature. Hack mode never runs unless both env vars are set.

use cranelift_codegen::ir::{Block, BlockArg, BlockCall, Function, Inst, Value};
use rustc_hash::FxHashMap;

use crate::pipeline::Analysis;

/// (branch inst, destination slot, target, args) for every edge in the
/// function, grouped by target.
fn edges_by_target(
    func: &Function,
) -> FxHashMap<Block, Vec<(Inst, usize, Vec<Option<Value>>)>> {
    let mut out: FxHashMap<Block, Vec<(Inst, usize, Vec<Option<Value>>)>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let dests = func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            for (s, bc) in dests.iter().enumerate() {
                let t = bc.block(&func.dfg.value_lists);
                let args: Vec<Option<Value>> = bc
                    .args(&func.dfg.value_lists)
                    .map(|a| match a {
                        BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                        _ => None,
                    })
                    .collect();
                out.entry(t).or_default().push((i, s, args));
            }
        }
    }
    out
}

/// Sound exact merge: positions whose args are the identical resolved SSA
/// value on every incoming edge. Drops the param and strips the slot.
pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    let hack = pliron_cfg::env_is("PLIRON_DUPWEB_HACK", "1");
    let hack_k: usize = pliron_cfg::env_get("PLIRON_DUPWEB_HACK_K")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut n = 0;
    // Bounded rounds: each merge can expose another (chains).
    for _ in 0..8 {
        let edges = edges_by_target(func);
        let mut merged_one = false;
        for (&t, es) in &edges {
            let ps = func.dfg.block_params(t).to_vec();
            if ps.len() < 2 || es.is_empty() {
                continue;
            }
            if es.iter().any(|(_, _, a)| a.len() != ps.len() || a.iter().any(|x| x.is_none())) {
                continue;
            }
            // The pair scan is edges x params^2 per block — cap wide
            // joins like webmerge does so the pass stays linear-ish.
            if es.len().saturating_mul(ps.len()) > 200_000 {
                continue;
            }
            for x in 0..ps.len() {
                for y in (x + 1)..ps.len() {
                    if func.dfg.value_type(ps[x]) != func.dfg.value_type(ps[y]) {
                        continue;
                    }
                    let same = es
                        .iter()
                        .filter(|(_, _, a)| a[x].unwrap() == a[y].unwrap())
                        .count();
                    let exact = same == es.len();
                    if !exact && !(hack && same + hack_k >= es.len() && same > 0) {
                        continue;
                    }
                    if !pliron_cfg::bisect("dupweb") {
                        continue;
                    }
                    if hack && !exact {
                        // UNSOUND measurement probe: merge as if the pair
                        // were provably equal — the divergent edge's uses
                        // rebind to the twin, a miscompile in general.
                        // Upper-bound instrumentation only.
                        tracing::info!(target: "pliron::dupweb",
                            "hack-merge {} {t} v{} <- v{} ({same}/{})",
                            func.name, ps[y], ps[x], es.len());
                        if drop_param(func, an, t, x, y) {
                            n += 1;
                            merged_one = true;
                        }
                        break;
                    }
                    if exact {
                        // Sound: drop param y, strip slot y from every edge.
                        if drop_param(func, an, t, x, y) {
                            tracing::info!(target: "pliron::dupweb",
                                "merge {} {t} v{} <- v{}", func.name, ps[y], ps[x]);
                            n += 1;
                            merged_one = true;
                        }
                        break;
                    }
                }
                if merged_one {
                    break;
                }
            }
            if merged_one {
                break;
            }
        }
        if !merged_one {
            break;
        }
    }
    n
}

/// Drop the `ix`-th param of `t`: uses rebind to the param one position
/// ahead (the caller proved them equal), the slot comes out of every
/// incoming edge. Returns false (nothing changed) when the shape is not
/// as expected.
fn drop_param(func: &mut Function, an: &mut Analysis, t: Block, twin: usize, ix: usize) -> bool {
    let ps = func.dfg.block_params(t).to_vec();
    if ix >= ps.len() || twin >= ps.len() || twin == ix {
        return false;
    }
    // Detach all params, re-append all but `ix`, then rebind: the
    // dropped param's uses go to the twin's new incarnation (aliasing an
    // attached block param is illegal, hence detach first), every other
    // param to its own.
    let old: Vec<Value> = func.dfg.detach_block_params(t).as_slice(&func.dfg.value_lists).to_vec();
    let mut inc: Vec<Option<Value>> = vec![None; old.len()];
    for (k, &v) in old.iter().enumerate() {
        if k == ix {
            continue;
        }
        let ty = func.dfg.value_type(v);
        inc[k] = Some(func.dfg.append_block_param(t, ty));
    }
    let Some(twinp_val) = inc[twin] else { return false };
    func.dfg.change_to_alias(old[ix], twinp_val);
    for (k, &v) in old.iter().enumerate() {
        if k == ix {
            continue;
        }
        func.dfg.change_to_alias(v, inc[k].unwrap());
    }
    // Strip slot ix from every edge into t.
    let mut todo: Vec<(Inst, usize)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let dests = func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            for (s, bc) in dests.iter().enumerate() {
                if bc.block(&func.dfg.value_lists) == t {
                    todo.push((i, s));
                }
            }
        }
    }
    for (i, s) in todo {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[i].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[s];
        let blk = bc.block(&dfg.value_lists);
        let args: Vec<BlockArg> = bc
            .args(&dfg.value_lists)
            .enumerate()
            .filter(|(k, _)| *k != ix)
            .map(|(_, a)| a)
            .collect();
        *bc = BlockCall::new(blk, args, &mut dfg.value_lists);
    }
    an.invalidate(func);
    true
}
