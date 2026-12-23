//! `PLIRON_BCHECK_NARROW`: image's `horizontal_sample` tap loop. The
//! checks are on `x = left + i as u32` (`x u< width`, i32), on the slice
//! range of pixel `idx = (y * width) + x as u64` (`4 idx u> 4 idx + 4`, an
//! overflow test, and `4 idx + 4 <= len`). The index goes through
//! `ireduce`, a 32-bit add and `uextend`; machine add and `ireduce` are
//! congruent mod 2^32, so a check proven in range in the wide domain sees
//! the true value, and the `uextend` is in range when its operand's wide
//! value is below 2^32 (a check of its own). The fast loop then reads
//! `uextend(left) + i`.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

const SRC: &str = "function %f(i64, i64, i32, i32, i32, i64, i64) -> f32 {
block0(v0: i64, v1: i64, v2: i32, v3: i32, v4: i32, v5: i64, v6: i64):
    v7 = iconst.i64 2
    v8 = iconst.i64 31
    v9 = band v1, v8
    v10 = ishl v9, v7
    v11 = iadd v0, v10
    v12 = iconst.i64 0
    v13 = f32const 0.0
    v14 = uextend.i64 v3
    v15 = uextend.i64 v4
    v16 = imul v14, v15
    v17 = iconst.i64 4
    v18 = iconst.i64 1
    jump block1(v0, v12, v13)
block1(v20: i64, v21: i64, v22: f32):
    v23 = icmp eq v20, v11
    brif v23, block2, block3
block2:
    return v22
block3:
    v24 = ireduce.i32 v21
    v25 = iadd v2, v24
    v26 = icmp uge v25, v4
    brif v26, block9, block4
block4:
    v27 = uextend.i64 v25
    v28 = iadd v16, v27
    v29 = ishl v28, v7
    v30 = iadd v29, v17
    v31 = icmp ugt v29, v30
    brif v31, block9, block5
block5:
    v32 = icmp uge v6, v30
    brif v32, block6, block9
block6:
    v33 = ishl v28, v17
    v34 = iadd v5, v33
    v35 = load.f32 notrap v34
    v36 = load.f32 notrap v20
    v37 = fmul v35, v36
    v38 = fadd v22, v37
    v39 = iadd v20, v17
    v40 = iadd v21, v18
    jump block1(v39, v40, v38)
block9 cold:
    trap user1
}";

const SRC_NOWIDTH: &str = "function %f(i64, i64, i32, i32, i32, i64, i64) -> f32 {
block0(v0: i64, v1: i64, v2: i32, v3: i32, v4: i32, v5: i64, v6: i64):
    v7 = iconst.i64 2
    v8 = iconst.i64 31
    v9 = band v1, v8
    v10 = ishl v9, v7
    v11 = iadd v0, v10
    v12 = iconst.i64 0
    v13 = f32const 0.0
    v14 = uextend.i64 v3
    v15 = uextend.i64 v4
    v16 = imul v14, v15
    v17 = iconst.i64 4
    v18 = iconst.i64 1
    jump block1(v0, v12, v13)
block1(v20: i64, v21: i64, v22: f32):
    v23 = icmp eq v20, v11
    brif v23, block2, block3
block2:
    return v22
block3:
    v24 = ireduce.i32 v21
    v25 = iadd v2, v24
    jump block4
block4:
    v27 = uextend.i64 v25
    v28 = iadd v16, v27
    v29 = ishl v28, v7
    v30 = iadd v29, v17
    v31 = icmp ugt v29, v30
    brif v31, block9, block5
block5:
    v32 = icmp uge v6, v30
    brif v32, block6, block9
block6:
    v33 = ishl v28, v17
    v34 = iadd v5, v33
    v35 = load.f32 notrap v34
    v36 = load.f32 notrap v20
    v37 = fmul v35, v36
    v38 = fadd v22, v37
    v39 = iadd v20, v17
    v40 = iadd v21, v18
    jump block1(v39, v40, v38)
block9 cold:
    trap user1
}";

fn traps_in_loops(f: &Function) -> usize {
    // Conditional branches into the trap block that sit inside a cycle.
    let mut cfg = cranelift_codegen::flowgraph::ControlFlowGraph::new();
    cfg.compute(f);
    let mut dt = cranelift_codegen::dominator_tree::DominatorTree::new();
    dt.compute(f, &cfg);
    let mut li = cranelift_codegen::loop_analysis::LoopAnalysis::new();
    li.compute(f, &cfg, &dt);
    f.layout
        .blocks()
        .filter(|&b| li.innermost_loop(b).is_some())
        .filter(|&b| {
            let t = f.layout.last_inst(b).unwrap();
            f.dfg.insts[t].opcode() == Opcode::Brif
                && f.dfg.insts[t]
                    .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                    .iter()
                    .any(|bc| {
                        let d = bc.block(&f.dfg.value_lists);
                        f.layout.first_inst(d).map(|i| f.dfg.insts[i].opcode()) == Some(Opcode::Trap)
                    })
        })
        .count()
}

fn run(src: &str) -> (usize, Function, Function) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    let n = pliron_clif_opt::bcheck::run(&mut f, &mut Analysis::default(), "t", true);
    cranelift_codegen::verifier::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    let cfg = Config { trials: 4000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
    (n, before, f)
}

#[test]
fn the_tap_loop_is_versioned_through_ireduce_and_uextend() {
    // This test binary holds only this test: the knob is read once.
    unsafe { std::env::set_var("PLIRON_BCHECK_NARROW", "1") };
    let (n, before, f) = run(SRC);
    assert!(n > 0, "not versioned:\n{}", f.display());
    // The original loop keeps its three checks; the fast copy has none.
    assert_eq!(traps_in_loops(&before), 3);
    assert_eq!(traps_in_loops(&f), 3, "{}", f.display());
    // The fast copy reads the index as `uextend(left) + i`.
    let text = f.display().to_string();
    assert!(text.contains("uextend.i64 v2"), "{text}");
    // With no `x u< width` the `uextend` needs its own range check
    // (`left + i <= u32::MAX`), and the fast copy still versions.
    let (n, _, f) = run(SRC_NOWIDTH);
    assert!(n > 0, "not versioned:\n{}", f.display());
    let text = f.display().to_string();
    assert!(text.contains("uextend.i64 v2"), "{text}");
    // The guard bounds the wide `left + i` by `u32::MAX`. Random trials
    // cannot see that check go (the wrap needs `left` near 2^32 and a
    // `len` past 2^34), so it is asserted on the text.
    assert!(text.contains("0xffff_ffff\n") || text.contains("0xffff_ffff "), "{text}");
}
