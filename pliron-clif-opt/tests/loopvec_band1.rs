//! `PLIRON_LOOPVEC_BAND1=1` and `loopvec::wants_loop` / `loopvec::may_vectorize`:
//! - `band(band(acc, 1), icmp eq ...)` (Rust's `acc &= a == b` on `bool`)
//!   vectorizes to `i8x16` SIMD, including exact-16 post-tested loops whose
//!   exit block defines local constants (`db == xb` in `exit_bare`).
//! - Escaped `band(acc, 1)` and non-1 masks (`band(acc, 3)`) with `icmp` deltas
//!   are rejected.
//! - `loopvec::wants_loop` agrees with `loopvec::run`, and `may_vectorize`
//!   accepts simple non-stack-slot scalar loops while rejecting stack-slot
//!   stores and calls.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{self, VecProbe, WideCaps};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn enable_band1() {
    unsafe {
        std::env::set_var("PLIRON_LOOPVEC_BAND1", "1");
    }
}

fn has_vector_inst(f: &Function) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| {
            f.dfg
                .inst_results(i)
                .iter()
                .any(|&r| f.dfg.value_type(r).is_vector())
                || matches!(f.dfg.insts[i].opcode(), Opcode::Shuffle | Opcode::Splat)
        })
}

fn find_block(f: &Function, target_idx: usize) -> Block {
    f.layout.blocks().nth(target_idx).unwrap()
}

fn query(f: &Function, h: Block, name: &str) -> bool {
    let cfg = ControlFlowGraph::with_function(f);
    let dt = DominatorTree::with_function(f, &cfg);
    let noalias = FxHashSet::default();
    let probe = VecProbe {
        noalias: &noalias,
        fname: name,
        cmp64: true,
        x64: false,
        wc: WideCaps::BASE,
        defer_pre_egraph: false,
    };
    loopvec::wants_loop(f, &cfg, &dt, h, &probe)
}

fn run_vec(f: &mut Function, name: &str) -> usize {
    loopvec::run(
        f,
        &mut Analysis::default(),
        name,
        &FxHashSet::default(),
        tcfg(),
        true,
        false,
        true,
        &FxHashMap::default(),
        WideCaps::BASE,
    )
}

#[test]
fn band1_vectorizes_exact16_and_matches_scalar() {
    enable_band1();
    let src = r#"
function %f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i8 1
    v4 = iconst.i64 16
    jump block1(v2, v3)

block1(v5: i64, v6: i8):
    v7 = iadd.i64 v0, v5
    v8 = load.i8 notrap v7
    v9 = iadd.i64 v1, v5
    v10 = load.i8 notrap v9
    v11 = icmp eq v8, v10
    v12 = band.i8 v6, v3
    v13 = band.i8 v12, v11
    v14 = iconst.i64 1
    v15 = iadd.i64 v5, v14
    v16 = icmp ult v15, v4
    brif v16, block1(v15, v13), block2

block2:
    v17 = iconst.i8 1
    v18 = band.i8 v13, v17
    v19 = iconst.i8 0
    v20 = select v18, v17, v19
    return v20
}
"#;
    let before = parse(src);
    let h = find_block(&before, 1);
    assert!(query(&before, h, "band1_exact16"), "wants_loop must return true");

    let mut after = before.clone();
    let n = run_vec(&mut after, "band1_exact16");
    assert_eq!(n, 1, "expected 1 vectorized loop\n{}", after.display());
    assert!(has_vector_inst(&after), "expected vector insts\n{}", after.display());

    let cfg = Config {
        trials: 32,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("diffcheck mismatch: {m}\n---- after\n{}", after.display());
    }
}

#[test]
fn band1_rejects_escaped_mask() {
    enable_band1();
    let src = r#"
function %f(i64, i64, i64) -> i8 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = iconst.i8 1
    v5 = iconst.i64 16
    jump block1(v3, v4)

block1(v6: i64, v7: i8):
    v8 = iadd.i64 v0, v6
    v9 = load.i8 notrap v8
    v10 = iadd.i64 v1, v6
    v11 = load.i8 notrap v10
    v12 = icmp eq v9, v11
    v13 = band.i8 v7, v4
    store.i8 notrap v13, v2
    v14 = band.i8 v13, v12
    v15 = iconst.i64 1
    v16 = iadd.i64 v6, v15
    v17 = icmp ult v16, v5
    brif v17, block1(v16, v14), block2

block2:
    return v14
}
"#;
    let before = parse(src);
    let h = find_block(&before, 1);
    assert!(
        !query(&before, h, "band1_escaped"),
        "escaped band(acc, 1) must not satisfy wants_loop"
    );
    let mut after = before.clone();
    assert_eq!(run_vec(&mut after, "band1_escaped"), 0);
}

#[test]
fn band1_rejects_non_one_mask() {
    enable_band1();
    let src = r#"
function %f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i8 3
    v4 = iconst.i64 16
    jump block1(v2, v3)

block1(v5: i64, v6: i8):
    v7 = iadd.i64 v0, v5
    v8 = load.i8 notrap v7
    v9 = iadd.i64 v1, v5
    v10 = load.i8 notrap v9
    v11 = icmp eq v8, v10
    v12 = band.i8 v6, v3
    v13 = band.i8 v12, v11
    v14 = iconst.i64 1
    v15 = iadd.i64 v5, v14
    v16 = icmp ult v15, v4
    brif v16, block1(v15, v13), block2

block2:
    return v13
}
"#;
    let before = parse(src);
    let h = find_block(&before, 1);
    assert!(
        !query(&before, h, "band1_mask3"),
        "band(acc, 3) with icmp mask delta must be rejected"
    );
    let mut after = before.clone();
    assert_eq!(run_vec(&mut after, "band1_mask3"), 0);
}

#[test]
fn may_vectorize_accepts_slice_loop_rejects_stack_store_and_call() {
    let slice_src = r#"
function %f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i8 1
    v4 = iconst.i64 16
    jump block1(v2, v3)

block1(v5: i64, v6: i8):
    v16 = iconst.i64 1
    v17 = imul.i64 v5, v16
    v7 = iadd.i64 v0, v17
    v8 = load.i8 notrap v7
    v9 = iadd.i64 v1, v17
    v10 = load.i8 notrap v9
    v11 = icmp eq v8, v10
    v12 = band.i8 v6, v11
    v13 = iconst.i64 1
    v14 = iadd.i64 v5, v13
    v15 = icmp ult v14, v4
    brif v15, block1(v14, v12), block2

block2:
    return v12
}
"#;
    let f_slice = parse(slice_src);
    let dt_slice = {
        let cfg = ControlFlowGraph::with_function(&f_slice);
        DominatorTree::with_function(&f_slice, &cfg)
    };
    let h_slice = find_block(&f_slice, 1);
    let body_slice: FxHashSet<Block> = [h_slice].into_iter().collect();
    assert!(loopvec::may_vectorize(&f_slice, &dt_slice, h_slice, &body_slice));

    let stack_src = r#"
function %f(i64) {
    ss0 = explicit_slot 64, align = 4
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = iconst.i64 0
    v3 = iconst.i64 16
    jump block1(v2)

block1(v4: i64):
    v5 = iconst.i64 4
    v6 = imul.i64 v4, v5
    v7 = iadd.i64 v0, v6
    v8 = load.i32 notrap v7
    v9 = iadd.i64 v1, v6
    store.i32 notrap v8, v9
    v10 = iconst.i64 1
    v11 = iadd.i64 v4, v10
    v12 = icmp ult v11, v3
    brif v12, block1(v11), block2

block2:
    return
}
"#;
    let f_stack = parse(stack_src);
    let dt_stack = {
        let cfg = ControlFlowGraph::with_function(&f_stack);
        DominatorTree::with_function(&f_stack, &cfg)
    };
    let h_stack = find_block(&f_stack, 1);
    let body_stack: FxHashSet<Block> = [h_stack].into_iter().collect();
    assert!(!loopvec::may_vectorize(&f_stack, &dt_stack, h_stack, &body_stack));

    let call_src = r#"
function %f(i64) {
    fn0 = %ext(i8)
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 16
    jump block1(v1)

block1(v3: i64):
    v4 = iadd.i64 v0, v3
    v5 = load.i8 notrap v4
    call fn0(v5)
    v6 = iconst.i64 1
    v7 = iadd.i64 v3, v6
    v8 = icmp ult v7, v2
    brif v8, block1(v7), block2

block2:
    return
}
"#;
    let f_call = parse(call_src);
    let dt_call = {
        let cfg = ControlFlowGraph::with_function(&f_call);
        DominatorTree::with_function(&f_call, &cfg)
    };
    let h_call = find_block(&f_call, 1);
    let body_call: FxHashSet<Block> = [h_call].into_iter().collect();
    assert!(!loopvec::may_vectorize(&f_call, &dt_call, h_call, &body_call));

    // Stride-56 struct loop with fdiv (nbody::advance shape) must be rejected.
    let stride_src = r#"
function %f(i64, f64) -> f64 {
block0(v0: i64, v1: f64):
    v2 = iconst.i64 0
    v3 = iconst.i64 5
    jump block1(v2, v1)

block1(v4: i64, v5: f64):
    v6 = iconst.i64 56
    v7 = imul.i64 v4, v6
    v8 = iadd.i64 v0, v7
    v9 = load.f64 notrap v8
    v10 = fdiv v5, v9
    v11 = iconst.i64 1
    v12 = iadd.i64 v4, v11
    v13 = icmp ult v12, v3
    brif v13, block1(v12, v10), block2

block2:
    return v10
}
"#;
    let f_stride = parse(stride_src);
    let dt_stride = {
        let cfg = ControlFlowGraph::with_function(&f_stride);
        DominatorTree::with_function(&f_stride, &cfg)
    };
    let h_stride = find_block(&f_stride, 1);
    let body_stride: FxHashSet<Block> = [h_stride].into_iter().collect();
    assert!(!loopvec::may_vectorize(&f_stride, &dt_stride, h_stride, &body_stride));

    // Indirect (loaded) address (gather shape) must be rejected.
    let gather_src = r#"
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 16
    jump block1(v2, v2)

block1(v4: i64, v5: i64):
    v6 = iconst.i64 8
    v7 = imul.i64 v4, v6
    v8 = iadd.i64 v0, v7
    v9 = load.i64 notrap v8
    v10 = iadd.i64 v1, v9
    v11 = load.i64 notrap v10
    v12 = iadd.i64 v5, v11
    v13 = iconst.i64 1
    v14 = iadd.i64 v4, v13
    v15 = icmp ult v14, v3
    brif v15, block1(v14, v12), block2

block2:
    return v12
}
"#;
    let f_gather = parse(gather_src);
    let dt_gather = {
        let cfg = ControlFlowGraph::with_function(&f_gather);
        DominatorTree::with_function(&f_gather, &cfg)
    };
    let h_gather = find_block(&f_gather, 1);
    let body_gather: FxHashSet<Block> = [h_gather].into_iter().collect();
    assert!(!loopvec::may_vectorize(&f_gather, &dt_gather, h_gather, &body_gather));

    // Nested loop (outer header containing inner backedge) must be rejected.
    let nested_src = r#"
function %f(i64) -> i8 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 4
    jump block1(v1, v1)

block1(v3: i64, v4: i8):
    jump block2(v1, v4)

block2(v5: i64, v6: i8):
    v7 = iadd.i64 v0, v5
    v8 = load.i8 notrap v7
    v9 = bor.i8 v6, v8
    v10 = iconst.i64 1
    v11 = iadd.i64 v5, v10
    v12 = icmp ult v11, v2
    brif v12, block2(v11, v9), block3

block3:
    v13 = iconst.i64 1
    v14 = iadd.i64 v3, v13
    v15 = icmp ult v14, v2
    brif v15, block1(v14, v9), block4

block4:
    return v9
}
"#;
    let f_nested = parse(nested_src);
    let dt_nested = {
        let cfg = ControlFlowGraph::with_function(&f_nested);
        DominatorTree::with_function(&f_nested, &cfg)
    };
    let h_nested = find_block(&f_nested, 1);
    let body_nested: FxHashSet<Block> = [
        find_block(&f_nested, 1),
        find_block(&f_nested, 2),
        find_block(&f_nested, 3),
    ]
    .into_iter()
    .collect();
    assert!(!loopvec::may_vectorize(&f_nested, &dt_nested, h_nested, &body_nested));
}
