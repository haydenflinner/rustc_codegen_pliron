//! `PLIRON_TMPARAM_NOLOOP=1`: `tailmergep` skips merging non-cold blocks inside
//! natural loops so hot loop bodies do not acquire parameterized phi-tail
//! jumps and extra register copies.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::loop_analysis::LoopAnalysis;
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::tailmergep;
use rustc_hash::FxHashSet;

fn run_tm(src: &str, skip_loop: bool) -> (cranelift_codegen::ir::Function, usize) {
    let mut func = parse_functions(src).unwrap().remove(0);
    let cfg = ControlFlowGraph::with_function(&func);
    let dt = DominatorTree::with_function(&func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(&func, &cfg, &dt);
    let mut skip = FxHashSet::default();
    if skip_loop {
        for b in func.layout.blocks() {
            if la.innermost_loop(b).is_some() && !func.layout.is_cold(b) {
                skip.insert(b);
            }
        }
    }
    let k = tailmergep::run_with_skip(&mut func, if skip_loop { Some(&skip) } else { None });
    let flags = settings::Flags::new(settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
        panic!("tailmergep produced invalid IR: {e}\n{}", func.display());
    }
    (func, k)
}

#[test]
fn tmparam_noloop_preserves_hot_loop_arms_and_still_merges_outside() {
    // Two identical non-cold blocks inside a natural loop jumping to the same
    // continuation with different operands.
    let in_loop = r#"
function u0:0(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1)

block1(v3: i64, v4: i64):
    v5 = iconst.i64 1
    v6 = band v3, v5
    brif v6, block2, block3

block2:
    v7 = iconst.i64 11
    v8 = iadd v4, v7
    store.i64 notrap v8, v2
    jump block4(v8)

block3:
    v9 = iconst.i64 22
    v10 = iadd v4, v9
    store.i64 notrap v10, v2
    jump block4(v10)

block4(v11: i64):
    v12 = iconst.i64 1
    v13 = isub v3, v12
    brif v13, block1(v13, v11), block5(v11)

block5(v14: i64):
    return v14
}
"#;
    let (_, k_off) = run_tm(in_loop, false);
    assert!(k_off >= 1, "without skip_loop, identical in-loop arms should merge");

    let (_, k_on) = run_tm(in_loop, true);
    assert_eq!(k_on, 0, "with skip_loop (PLIRON_TMPARAM_NOLOOP=1), non-cold in-loop arms must not merge");

    // Outside a loop, identical arms MUST still merge even with skip_loop=true.
    let outside_loop = r#"
function u0:0(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    brif v0, block1, block2

block1:
    v3 = iconst.i64 11
    v4 = iadd v1, v3
    store.i64 notrap v4, v2
    jump block3(v4)

block2:
    v5 = iconst.i64 22
    v6 = iadd v1, v5
    store.i64 notrap v6, v2
    jump block3(v6)

block3(v7: i64):
    return v7
}
"#;
    let (_, k_out) = run_tm(outside_loop, true);
    assert!(k_out >= 1, "outside loops, identical arms must still merge");
}
