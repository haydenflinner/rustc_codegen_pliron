//! Step `tzcmp` (`PLIRON_TZCMP`): `x >=u K` on a multiple of `2^t >= K`
//! is `x != 0`. png's `chunks_exact(32)` zips test each stream's remaining
//! length (`len & -32`, stepped by -32) against 32 on every trip. Also the
//! two late shapes the same loops leave: edgesink's back-edge block
//! (`PLIRON_EDGESINK_NOBACK`) and the out cursor's `p + 32 == 0` after a
//! store through `p` (`PLIRON_TOPPAGE_LATE`). Differentially checked.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap_or_else(|e| panic!("{e}\n{src}")).remove(0)
}

fn verify(f: &Function) {
    cranelift_codegen::verifier::verify_function(f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

fn same(before: &Function, after: &Function) {
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

fn conds(f: &Function) -> Vec<IntCC> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter_map(|i| match f.dfg.insts[i] {
            InstructionData::IntCompare { cond, .. } => Some(cond),
            _ => None,
        })
        .collect()
}

/// Two streams' remaining lengths, `a & -M` and `b & -M`, each stepped by
/// -32 while `>= 32`; returns how many trips ran.
fn chunks(m: i64, step: i64) -> String {
    format!(
        "function %f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v2 = iconst.i64 -{m}
    v3 = band v0, v2
    v4 = band v1, v2
    v5 = isub v4, v3
    v6 = iconst.i64 0
    jump block1(v3, v6)
block1(v10: i64, v11: i64):
    v12 = iconst.i64 32
    v13 = icmp uge v10, v12
    brif v13, block2, block3(v11)
block2:
    v14 = iadd v10, v5
    v15 = icmp ult v14, v12
    brif v15, block3(v11), block4
block4:
    v16 = iconst.i64 -{step}
    v17 = iadd v10, v16
    v18 = iconst.i64 1
    v19 = iadd v11, v18
    jump block1(v17, v19)
block3(v20: i64):
    return v20
}}"
    )
}

#[test]
fn a_multiple_of_32_against_32_is_a_zero_test() {
    let before = parse(&chunks(32, 32));
    let mut f = before.clone();
    assert_eq!(pliron_clif_opt::tzcmp::run(&mut f), 2, "{}", f.display());
    verify(&f);
    same(&before, &f);
    assert_eq!(conds(&f), vec![IntCC::NotEqual, IntCC::Equal], "{}", f.display());
}

#[test]
fn a_step_that_breaks_the_multiple_keeps_the_compare() {
    // Stepped by 16: the length reaches 16, which is not `>= 32`.
    let before = parse(&chunks(32, 16));
    let mut f = before.clone();
    assert_eq!(pliron_clif_opt::tzcmp::run(&mut f), 0, "{}", f.display());
    // Masked to 16: same.
    let mut g = parse(&chunks(16, 32));
    assert_eq!(pliron_clif_opt::tzcmp::run(&mut g), 0, "{}", g.display());
}

/// A rotated `chunks_exact` loop: the latch steps the cursors and tests the
/// length; the cursor steps are used only on the back edge.
const LATCH: &str = "function %f(i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 -32
    v4 = band v2, v3
    brif v4, block1(v0, v1, v4), block2
block1(v10: i64, v11: i64, v12: i64):
    v13 = load.i8x16 notrap v11
    store notrap v13, v10
    v14 = iconst.i64 32
    v15 = iadd v10, v14
    v16 = iadd v11, v14
    v17 = isub v12, v14
    brif v17, block1(v15, v16, v17), block2
block2:
    return
}";

#[test]
fn edgesink_noback_leaves_the_cursor_steps_in_the_latch() {
    let before = parse(LATCH);
    let mut f = before.clone();
    pliron_clif_opt::edgesink::run_with(&mut f, false);
    assert_eq!(f.layout.blocks().count(), 4, "the default sinks onto the back edge:\n{}", f.display());
    let mut g = before.clone();
    pliron_clif_opt::edgesink::run_with(&mut g, true);
    verify(&g);
    assert_eq!(g.layout.blocks().count(), 3, "{}", g.display());
}

#[test]
fn toppage_late_folds_the_stepped_cursors_null_test() {
    // `p + 32 == 0` after a store through `p`.
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i8 7
    store notrap v2, v0
    v3 = iconst.i64 32
    v4 = iadd v0, v3
    v5 = iconst.i64 0
    v6 = icmp eq v4, v5
    brif v6, block1, block2
block1:
    return v5
block2:
    return v1
}";
    let mut f = parse(src);
    let cfg = ControlFlowGraph::with_function(&f);
    assert_eq!(pliron_clif_opt::jumpthread::fold_top_page_tests(&mut f, &cfg), 0, "{}", f.display());
    assert_eq!(pliron_clif_opt::jumpthread::fold_top_page_tests_with(&mut f, &cfg, true), 1, "{}", f.display());
    verify(&f);
    let icmps = f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).filter(|&i| f.dfg.insts[i].opcode() == Opcode::Icmp).count();
    assert_eq!(icmps, 0, "{}", f.display());
    // An offset past the page proves nothing.
    let mut g = parse(&src.replace("iconst.i64 32", "iconst.i64 8192"));
    let cfg = ControlFlowGraph::with_function(&g);
    assert_eq!(pliron_clif_opt::jumpthread::fold_top_page_tests_with(&mut g, &cfg, true), 0, "{}", g.display());
}
