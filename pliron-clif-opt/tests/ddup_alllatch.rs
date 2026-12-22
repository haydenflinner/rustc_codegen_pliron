//! `PLIRON_DDUP_ALLLATCH=1`: `dispatch_dup` copies a loop header into its
//! latches only when every back edge gets a copy. Here the `continue` latch
//! (`body`) ends in a conditional branch and the other latch in a `jump`:
//! a copy into the `jump` latch alone gave the loop a second header (core's
//! `Big64x20::mul_digits` under `PLIRON_EGSAFE_I128=1`, whose `retsz =
//! max(..)` latch became `umax; jump`). The entry edge may still take a
//! copy. Its own test binary: the knob is read once.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, Function, InstructionData};

const SRC: &str = "function %f(i64, i64) -> i64 {
    block0(v0: i64, v1: i64):
        v20 = iconst.i64 1
        v21 = iconst.i64 3
        jump block1(v0)

    block1(v2: i64):
        v3 = icmp eq v2, v1
        v4 = iadd v2, v20
        brif v3, block4(v2), block2(v2, v4)

    block2(v5: i64, v6: i64):
        v7 = band v5, v20
        brif v7, block1(v6), block3(v6)

    block3(v8: i64):
        v9 = imul v8, v21
        jump block1(v9)

    block4(v10: i64):
        return v10
    }";

fn jumps_to(f: &Function, b: Block, to: Block) -> bool {
    let t = f.layout.last_inst(b).unwrap();
    matches!(f.dfg.insts[t], InstructionData::Jump { destination, .. }
        if destination.block(&f.dfg.value_lists) == to)
}

#[test]
fn a_header_is_not_copied_into_some_of_its_latches() {
    unsafe { std::env::set_var("PLIRON_DDUP_ALLLATCH", "1") };
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let blk = |n| Block::from_u32(n);
    let cfg = ControlFlowGraph::with_function(&f);
    let dom = DominatorTree::with_function(&f, &cfg);
    pliron_clif_opt::jumpthread::dispatch_dup(&mut f, &cfg, &dom);
    assert!(jumps_to(&f, blk(3), blk(1)), "the jump latch took a copy of the header:\n{}", f.display());
}
