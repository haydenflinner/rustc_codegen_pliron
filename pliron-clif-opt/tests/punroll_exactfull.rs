//! `PLIRON_PEEL_EXACTFULL=1`: a rotated counted loop whose bound is the
//! magic-division expansion of `x % 9` is peeled as one full compare
//! cascade. Generic runtime unrolling must not fire first: it puts the
//! maximum-length iteration in an 8-wide group and leaves every shorter
//! trip in a rolled residual (arrayvec's `for j in 0..x % 9` pushes).

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::ir::Function;
use cranelift_codegen::loop_analysis::LoopAnalysis;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::pipeline::Analysis;

/// The loop shape after rotation: `block14` is the natural-loop header,
/// its own bottom `icmp uge j1, n` is the counting exit, and the latch
/// (`block15`) is the capacity check. `n` is only available as the
/// full-width magic expansion of `x % 9`, truncated to i32.
const SRC: &str = r#"
function u0:0(i64) -> i32 fast {
    ss0 = explicit_slot 36, align = 4

block0(v0: i64):
    v147 = iconst.i64 -2049638230412172401
    v149 = iconst.i64 3
    v7 = iconst.i64 9
    v148 = umulhi v0, v147
    v150 = ushr v148, v149
    v151 = imul v150, v7
    v152 = isub v0, v151
    v30 = ireduce.i32 v152
    v6 = stack_addr.i64 ss0
    v31 = iconst.i64 32
    v32 = iadd v6, v31
    v8 = iconst.i32 0
    store.i32 notrap v8, v32
    jump block4(v8, v8, v8)

block4(v45: i32, v146: i32, v189: i32):
    v46 = icmp ult v45, v30
    brif v46, block6(v45, v146, v189), block5(v146)

block5(v229: i32):
    return v229

block6(v226: i32, v227: i32, v228: i32):
    v145 = iconst.i32 8
    v112 = icmp ult v227, v145
    brif v112, block14(v226, v227, v228), block13

block13 cold:
    trap user1

block14(v235: i32, v236: i32, v237: i32):
    v180 = iconst.i64 63
    v105 = iconst.i32 65535
    v186 = iconst.i64 2
    v13 = iconst.i32 1
    v192 = iconst.i32 4
    v142 = uextend.i64 v237
    v102 = band v142, v180
    v103 = ushr.i64 v0, v102
    v104 = ireduce.i32 v103
    v106 = band v104, v105
    v185 = uextend.i64 v236
    v187 = ishl v185, v186
    v188 = iadd.i64 v6, v187
    store.i32 notrap v106, v188
    v123 = load.i32 notrap v32
    v125 = iadd v123, v13
    store.i32 notrap v125, v32
    v95 = iadd v235, v13
    v193 = iadd v237, v192
    v230 = icmp uge v95, v30
    brif v230, block5(v125), block15

block15:
    v140 = iconst.i32 8
    v238 = icmp.i32 ult v125, v140
    brif v238, block14(v95, v125, v193), block13
}
"#;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn loops(f: &Function) -> usize {
    let cfg = ControlFlowGraph::with_function(f);
    let dt = DominatorTree::with_function(f, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(f, &cfg, &dt);
    la.loops().count()
}

fn run_punroll(src: &str) -> Function {
    // Every test in this binary sets the same value before the first
    // pliron-cfg read.
    unsafe { std::env::set_var("PLIRON_PEEL_EXACTFULL", "1") };
    let mut f = parse(src);
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    verify_function(&f, &flags).unwrap_or_else(|e| panic!("input: {e}\n{}", f.display()));
    pliron_clif_opt::punroll::run(
        &mut f,
        &mut Analysis::default(),
        "exactfull_push",
        &Default::default(),
        false,
    );
    pliron_clif_opt::jumpthread::remove_unreachable_blocks(&mut f);
    verify_function(&f, &flags).unwrap_or_else(|e| panic!("output: {e}\n{}", f.display()));
    f
}

#[test]
fn exact_small_rotated_loop_is_fully_peeled() {
    let f = run_punroll(SRC);
    let s = f.display().to_string();
    assert_eq!(loops(&f), 0, "exact ≤8 push loop must not leave a residual loop\n{s}");
    // Eight peeled stores to the array plus the len initialization and the
    // peeled len updates. Far fewer means the ordinary four-copy peel (or
    // worse, the runtime unroll) fired instead of the exact full peel.
    let stores = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode().can_store())
        .count();
    assert!(stores >= 12, "want the full eight-push cascade, only {stores} stores\n{s}");
}

#[test]
fn wrong_magic_remainder_is_not_a_small_exact_trip() {
    // One bit in the magic multiplier: this is no longer division by 9,
    // so the remainder ceiling is not a fact and full peeling must not
    // delete the loop.
    let f = run_punroll(&SRC.replace("-2049638230412172401", "-2049638230412172400"));
    assert!(loops(&f) > 0, "wrong magic constant must not fully peel\n{}", f.display());
}
