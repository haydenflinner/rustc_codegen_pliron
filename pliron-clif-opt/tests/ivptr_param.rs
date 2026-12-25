//! ivptr under `PLIRON_IVPTR_PARAM=1`: the loop's base reaches it as a
//! parameter of a block with one incoming edge (jump threading leaves
//! that: blind-sig's `mac::long` under `PLIRON_NFOLD_EARLY`, the inner
//! loop's `acc + 8i + 8` passed through the block ahead of it). The
//! entry pointer `v0` equals `B + 8*(i0 - 1)` only once `v31` is read as
//! the edge's `v0 + 8`. Differentially checked.

use cranelift_codegen::ir::Opcode;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

const SRC: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = iconst.i64 0
    v30 = iconst.i64 8
    v32 = iadd v0, v30
    jump block5(v32)
block5(v31: i64):
    v33 = iconst.i64 8
    v34 = isub v31, v33
    jump block1(v3, v0, v2)
block1(v10: i64, v11: i64, v12: i64):
    v13 = uload8.i64 notrap v11
    v14 = iadd v10, v13
    v15 = iconst.i64 3
    v16 = ishl v12, v15
    v17 = iadd v34, v16
    v18 = iconst.i64 1
    v19 = iadd v12, v18
    v20 = icmp ult v19, v1
    brif v20, block1(v14, v17, v19), block2
block2:
    return v14
}";

#[test]
fn base_behind_a_single_predecessor_param_is_matched() {
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut off = before.clone();
    assert_eq!(pliron_clif_opt::ivptr::run_with(&mut off, &mut Analysis::default(), false), 0, "{}", off.display());

    let mut after = before.clone();
    assert_eq!(pliron_clif_opt::ivptr::run_with(&mut after, &mut Analysis::default(), true), 1, "{}", after.display());
    // The back edge's pointer arg is now `v11 + 8`.
    let b1 = cranelift_codegen::ir::Block::from_u32(1);
    let t = after.layout.last_inst(b1).unwrap();
    let dests = after.dfg.insts[t].branch_destination(&after.dfg.jump_tables, &after.dfg.exception_tables);
    let Some(cranelift_codegen::ir::BlockArg::Value(v)) = dests[0].args(&after.dfg.value_lists).nth(1) else { panic!() };
    let i = after.dfg.value_def(v).inst().expect("an instruction");
    assert_eq!(after.dfg.insts[i].opcode(), Opcode::Iadd, "{}", after.display());
    assert!(after.dfg.inst_args(i).contains(&cranelift_codegen::ir::Value::from_u32(11)), "{}", after.display());
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }

    // A param whose block has two incoming edges is not looked through.
    let two = SRC
        .replace("    jump block5(v32)\n", "    brif v1, block5(v32), block5(v0)\n");
    let mut f = cranelift_reader::parse_functions(&two).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::ivptr::run_with(&mut f, &mut Analysis::default(), true), 0, "{}", f.display());
}
