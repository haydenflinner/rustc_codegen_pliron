//! Loop-aware repair of static branch hints (`PLIRON_LOOPPLACE=1`).
//!
//! `brhint`'s scalar-`x == 0` rule is a useful function-level heuristic
//! (nulls, empty lengths and error codes are cold), but it is not a reliable
//! data-frequency hint inside a loop: enum/discriminant zeroes and empty
//! sentinels in hot scans are often the common case. Emission-time placement already
//! has the stronger structural facts there — back edges, loop exits and
//! whether a successor remains in the loop — but a stored unlikely-arm hint
//! wins over those facts in the edge-weight tie-breaks. This pass removes
//! scalar-zero hints on branches inside a natural loop, leaving cascade and
//! mask hints (which encode shape rather than a bare zero guess) alone.
//!
//! It is a placement pass only in the strict sense that it edits layout
//! metadata consumed by machine block placement; it does not rewrite CFG or
//! instructions, and it runs after `brhint` so no later step needs to know
//! about the repair.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, Function, InstructionData, Opcode, Value};

use crate::pipeline::Analysis;

fn zero_test(func: &Function, b: Block) -> Option<[Block; 2]> {
    let Some(t) = func.layout.last_inst(b) else {
        return None;
    };
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    let Some(ci) = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst() else {
        return None;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args,
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
        return None;
    }
    let x = func.dfg.resolve_aliases(args[0]);
    let y = func.dfg.resolve_aliases(args[1]);
    let zero = |v: Value| crate::loopidiom::iconst(func, v) == Some(0);
    let v = if zero(y) {
        x
    } else if zero(x) {
        y
    } else {
        return None;
    };
    // Mask results are not scalar null/empty tests. `brhint` has separate
    // rules for them; loopplace does not second-guess those rules here.
    if matches!(
        func.dfg
            .value_def(v)
            .inst()
            .map(|i| func.dfg.insts[i].opcode()),
        Some(Opcode::Band | Opcode::Bor | Opcode::Bxor)
    ) {
        return None;
    }
    Some([
        blocks[0].block(&func.dfg.value_lists),
        blocks[1].block(&func.dfg.value_lists),
    ])
}

fn jump_dest(func: &Function, b: Block) -> Option<Block> {
    let t = func.layout.last_inst(b)?;
    let InstructionData::Jump { destination, .. } = func.dfg.insts[t] else {
        return None;
    };
    Some(destination.block(&func.dfg.value_lists))
}

/// Both arms of a short diamond reach the same in-loop merge directly (one
/// arm may itself be the merge). Long divergent paths keep `brhint`'s data
/// guess: the fallthrough shape there is a frequency question, not just the
/// extra merge jump this pass is trying to avoid.
fn short_diamond(func: &Function, dests: [Block; 2]) -> bool {
    if dests[0] == dests[1] {
        return false;
    }
    let ends0 = [dests[0], jump_dest(func, dests[0]).unwrap_or(dests[0])];
    let ends1 = [dests[1], jump_dest(func, dests[1]).unwrap_or(dests[1])];
    ends0.iter().any(|x| ends1.contains(x))
}

/// Clear in-loop scalar-zero unlikely hints. Returns the number cleared.
pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    let a = an.cfg_dt_la(func);
    let mut clear = Vec::new();
    for b in func.layout.blocks() {
        // Arm 0 is the layout/source-order-first successor. When the zero
        // guess marks that arm unlikely it actively reverses the in-loop
        // order; when arm 1 is marked the hint only reaffirms the order the
        // tie-break would pick anyway, so touching it can only perturb
        // regalloc frequencies without a placement benefit.
        if func.layout.unlikely_arm(b) != Some(0) {
            continue;
        }
        let Some(lp) = a.la.innermost_loop(b) else {
            continue;
        };
        // Only an in-loop diamond/test whose both arms remain in the loop
        // has no structural frequency evidence. A zero test at a loop exit
        // keeps brhint's hint: zero-as-exit is usually the rare null/empty
        // case, and the exit edge is already structurally cold anyway.
        if zero_test(func, b).is_some_and(|dests| {
            dests.iter().all(|&s| a.la.is_in_loop(s, lp)) && short_diamond(func, dests)
        }) {
            clear.push(b);
        }
    }
    drop(a);
    let n = clear.len();
    for b in clear {
        func.layout.clear_unlikely_arm(b);
    }
    if n > 0 && pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::loopplace", "{}: {} in-loop zero hints cleared", func.name, n);
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v10 = iconst.i64 0
    v9 = icmp eq v0, v10
    brif v9, block4, block1
block1:
    v11 = icmp eq v0, v10
    brif v11, block2, block3
block2:
    v12 = iadd v0, v10
    jump block3
block3:
    jump block1
block4:
    return v0
}";

    #[test]
    fn clears_only_in_loop_scalar_zero_hint() {
        let mut func = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
        let mut an = Analysis::default();
        // `brhint` marks the `v0 == 0` arm of block1 unlikely. The same
        // shape at the entry is outside the loop and must survive.
        crate::brhint::run(&mut func, &mut an);
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(1)), Some(0));
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(0)), Some(0));
        assert_eq!(run(&mut func, &mut an), 1);
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(1)), None);
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(0)), Some(0));
    }

    #[test]
    fn keeps_in_loop_mask_hint() {
        const MASK: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    jump block1
block1:
    v10 = iconst.i64 1
    v11 = iconst.i64 0
    v12 = band v0, v10
    v13 = icmp eq v12, v11
    brif v13, block2, block3
block2:
    jump block1
block3:
    return v0
}";
        let mut func = cranelift_reader::parse_functions(MASK).unwrap().remove(0);
        let mut an = Analysis::default();
        crate::brhint::run(&mut func, &mut an);
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(1)), Some(1));
        assert_eq!(run(&mut func, &mut an), 0);
        assert_eq!(func.layout.unlikely_arm(Block::from_u32(1)), Some(1));
    }
}
