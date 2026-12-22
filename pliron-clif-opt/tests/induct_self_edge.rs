//! `PLIRON_INDUCT_SELF_EDGE=1`: when a loop backedge passes the induction
//! variable `iv` unchanged (`step == 0`), `indvars` carries the derived param
//! `np` unchanged instead of recomputing `base + iv*mul` inside the loop.
//! Without this, a second `indvars` round sees that `imul` in the loop body
//! and duplicates `np` into a shadow param (`petgraph` `dijkstra`'s
//! `v4029`/`v4069`).

use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::indvars;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vmap::VMap;

fn count_imul(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(
                func.dfg.insts[i],
                InstructionData::Binary {
                    opcode: Opcode::Imul,
                    ..
                }
            ) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn unchanged_iv_backedge_reuses_derived_param() {
    // SAFETY: single test in this binary sets the knob before indvars reads it.
    unsafe {
        std::env::set_var("PLIRON_INDUCT_SELF_EDGE", "1");
    }
    let src = "
function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    jump block1(v4, v0)

block1(v10: i64, v11: i64):
    v12 = icmp ult v10, v1
    brif v12, block2, block4(v11)

block2:
    v13 = iconst.i64 1
    v14 = band v10, v13
    brif v14, block1(v10, v11), block3

block3:
    v20 = iconst.i64 8
    v21 = imul v10, v20
    v23 = iadd v10, v13
    v24 = iadd v11, v21
    jump block1(v23, v24)

block4(v30: i64):
    return v30
}";
    let mut func = parse_functions(src).unwrap().remove(0);
    let h = func
        .layout
        .blocks()
        .nth(1)
        .unwrap();
    let params_before = func.dfg.block_params(h).len();

    let mut an = Analysis::default();
    let mut derived = VMap::default();
    let changed = indvars::run(&mut func, &mut an, &pliron_clif_opt::target::Target::host(), &mut derived);
    assert!(changed > 0, "expected indvars to reduce v10 * 8:\n{}", func.display());
    assert_eq!(
        func.dfg.block_params(h).len(),
        params_before + 1,
        "expected exactly one derived param:\n{}",
        func.display()
    );
    // The `block2 -> block1` backedge carries `v10` unchanged, so it must NOT
    // emit `imul v10, 8` inside the loop.
    assert_eq!(
        count_imul(&func),
        1,
        "expected only the entry-edge imul (no in-loop imul):\n{}",
        func.display()
    );

    // A second `indvars` round must NOT duplicate the derived param.
    an.invalidate(&func);
    indvars::run(&mut func, &mut an, &pliron_clif_opt::target::Target::host(), &mut derived);
    assert_eq!(
        func.dfg.block_params(h).len(),
        params_before + 1,
        "second indvars round duplicated derived param:\n{}",
        func.display()
    );

    let flags = settings::Flags::new(settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
        panic!("indvars produced invalid IR: {e}\n{}", func.display());
    }
}
