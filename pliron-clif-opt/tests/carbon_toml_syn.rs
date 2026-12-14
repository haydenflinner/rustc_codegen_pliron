//! Regression tests for `carbon/toml-syn-iropt` CLIF optimizations.

use std::sync::Arc;

use cranelift_codegen::ir::{Opcode, UserExternalName};
use cranelift_reader::parse_functions;
use pliron_clif_opt::memcmpk::{Tables, fold_const_loads};

#[test]
fn clif_constload_folds_rodata_loads_through_single_pred_param() {
    let clif = r#"
function u0:0(i64) -> i32 fast {
    gv0 = symbol u1:7

block0(v0: i64):
    v1 = symbol_value.i64 gv0
    jump block1(v1)

block1(v2: i64):
    v3 = uload16.i32 notrap v2
    v4 = sload8.i32 notrap v2+2
    v5 = iadd v3, v4
    return v5
}
"#;
    let mut f = parse_functions(clif).expect("parse").remove(0);
    // Bind `u1:7` in `user_named_funcs` (`parse_functions` interns `u1:7`).
    let has_ns1 = f
        .params
        .user_named_funcs()
        .values()
        .any(|u| *u == UserExternalName { namespace: 1, index: 7 });
    assert!(has_ns1);

    let mut tables = Tables::default();
    // Bytes: `[0x62, 0x22, 0xfe]` -> `uload16` = `0x2262`, `sload8` at `+2` = `-2`.
    tables.insert(7, Arc::from(&[0x62u8, 0x22, 0xfe][..]));

    // With empty tables (baseline behavior), loads stay in memory.
    let mut base_f = f.clone();
    assert_eq!(fold_const_loads(&mut base_f, &Tables::default(), true), 0);
    let base_loads = base_f
        .layout
        .blocks()
        .flat_map(|b| base_f.layout.block_insts(b))
        .filter(|&i| matches!(base_f.dfg.insts[i].opcode(), Opcode::Uload16 | Opcode::Sload8))
        .count();
    assert_eq!(base_loads, 2);

    // With `fold_const_loads`: both loads fold to `iconst` (`0x2262` and `-2`).
    let folded = fold_const_loads(&mut f, &tables, true);
    assert_eq!(folded, 2);
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&f, &flags).expect("valid CLIF after fold_const_loads");
    let rem_loads = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Uload16 | Opcode::Sload8))
        .count();
    assert_eq!(rem_loads, 0);
}

#[test]
fn clif_niche_discr_folds_entry_cmov_chain_to_single_raw_compare() {
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use rustc_hash::FxHashSet;

    // Exact CLIF shape of `syn::buffer::Entry` discriminant check (`discr == 4` -> `raw == 5`):
    let clif = r#"
function u0:0(i32) -> i8 fast {
block0(v0: i32):
    v1 = iconst.i32 2
    v2 = isub v0, v1
    v3 = uextend.i64 v2
    v4 = iconst.i64 1
    v5 = iadd v3, v4
    v6 = icmp uge v0, v1
    v7 = iconst.i64 0
    v8 = select v6, v5, v7
    v9 = iconst.i64 4
    v10 = icmp eq v8, v9
    return v10
}
"#;
    let nonnull = FxHashSet::default();
    let derived = Default::default();
    let mut base_f = parse_functions(clif).expect("parse").remove(0);
    let cfg = ControlFlowGraph::with_function(&base_f);
    let nn = pliron_clif_opt::jumpthread::NonNull::new(
        &base_f,
        &cfg,
        &nonnull,
        &derived,
    );
    assert_eq!(
        pliron_clif_opt::niche::run_with_niche_discr(&mut base_f, &nn, false, false),
        0,
        "legacy niche fold rejects non-zero discriminant compares"
    );

    let mut opt_f = parse_functions(clif).expect("parse").remove(0);
    let cfg = ControlFlowGraph::with_function(&opt_f);
    let nn = pliron_clif_opt::jumpthread::NonNull::new(
        &opt_f,
        &cfg,
        &nonnull,
        &derived,
    );
    assert_eq!(
        pliron_clif_opt::niche::run_with_niche_discr(&mut opt_f, &nn, false, true),
        1,
        "PLIRON_NICHE_DISCR folds multi-variant niche select compare"
    );
    pliron_clif_opt::jumpthread::remove_dead_insts(&mut opt_f, true);
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&opt_f, &flags).expect("valid CLIF after niche_discr");

    let selects = opt_f
        .layout
        .blocks()
        .flat_map(|b| opt_f.layout.block_insts(b))
        .filter(|&i| opt_f.dfg.insts[i].opcode() == Opcode::Select)
        .count();
    assert_eq!(selects, 0, "Select must become dead and be removed");
    let icmps: Vec<_> = opt_f
        .layout
        .blocks()
        .flat_map(|b| opt_f.layout.block_insts(b))
        .filter(|&i| opt_f.dfg.insts[i].opcode() == Opcode::Icmp)
        .collect();
    assert_eq!(icmps.len(), 1, "Entire 7-op chain collapses to 1 icmp");
}

#[test]
fn brthread_eq_and_eqtree_table_collapse_keyword_daisy_chain() {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;

    // Exact CFG shape of `syn::ident::parsing::accept_as_ident` (`match &str`):
    // sequential `(if len == L_i { if payload == P_i { return 0 } })` diamonds
    // with duplicate lengths (`len == 5` and `len == 2` appear twice).
    let clif = r#"
function u0:0(i64, i32) -> i8 fast {
block0(v0: i64, v1: i32):
    v2 = iconst.i64 1
    v3 = iconst.i64 8
    v4 = iconst.i8 1
    jump block192(v2, v3, v4)

block192(v10: i64, v12: i64, v91: i8):
    v5 = iconst.i64 0
    v6 = iadd v0, v5
    v7 = iconst.i32 0
    v8 = iadd v1, v7
    v11 = icmp eq v6, v10
    brif v11, block10(v8), block1

block10(v80: i32):
    v100 = iconst.i32 95
    v101 = icmp eq v80, v100
    v300 = iconst.i8 0
    brif v101, block90(v300), block1

block1:
    v13 = icmp eq v6, v12
    brif v13, block11, block2

block11:
    v102 = iconst.i32 101
    v103 = icmp eq v8, v102
    v301 = iconst.i8 0
    brif v103, block90(v301), block2

block2:
    v14 = iconst.i64 2
    v15 = icmp eq v6, v14
    brif v15, block12, block3

block12:
    v104 = iconst.i32 102
    v105 = icmp eq v8, v104
    v302 = iconst.i8 0
    brif v105, block90(v302), block3

block3:
    v16 = iconst.i64 5
    v17 = icmp eq v6, v16
    brif v17, block13, block4

block13:
    v106 = iconst.i32 103
    v107 = icmp eq v8, v106
    v303 = iconst.i8 0
    brif v107, block90(v303), block4

block4:
    v18 = iconst.i64 6
    v19 = icmp eq v6, v18
    brif v19, block14, block5

block14:
    v108 = iconst.i32 104
    v109 = icmp eq v8, v108
    v304 = iconst.i8 0
    brif v109, block90(v304), block5

block5:
    v20 = iconst.i64 3
    v21 = icmp eq v6, v20
    brif v21, block15, block6

block15:
    v110 = iconst.i32 105
    v111 = icmp eq v8, v110
    v305 = iconst.i8 0
    brif v111, block90(v305), block6

block6:
    v200 = iconst.i8 0
    brif v17, block16(v200), block7

block16(v201: i8):
    v112 = iconst.i32 106
    v113 = icmp eq v8, v112
    brif v113, block90(v201), block7

block7:
    brif v15, block17, block90(v91)

block17:
    v114 = iconst.i32 107
    v115 = icmp eq v8, v114
    v307 = iconst.i8 0
    brif v115, block90(v307), block90(v91)

block90(v90: i8):
    return v90
}
"#;
    // Baseline (`eq_on = false`): every `block1..block7` has 2 predecessors,
    // so neither `brthread` nor `eqtree` fires.
    let mut base_f = parse_functions(clif).expect("parse").remove(0);
    let cfg = ControlFlowGraph::with_function(&base_f);
    let mut dt = DominatorTree::new();
    dt.compute(&base_f, &cfg);
    assert_eq!(
        pliron_clif_opt::brthread::run_with_opts(&mut base_f, &cfg, &dt, false),
        0
    );
    assert_eq!(
        pliron_clif_opt::eqtree::run_with_opts(&mut base_f, &pliron_cfg::target::Target::host(), false),
        0
    );

    // With `PLIRON_BRTHREAD_EQ=1` + `PLIRON_EQTREE_TABLE=1`: all arm misses
    // thread to the next same-length arm (or `block91`) and the 6 distinct
    // lengths (`1, 2, 3, 5, 6, 8`) collapse into one `br_table`.
    let mut opt_f = parse_functions(clif).expect("parse").remove(0);
    let cfg = ControlFlowGraph::with_function(&opt_f);
    let mut dt = DominatorTree::new();
    dt.compute(&opt_f, &cfg);
    let threaded = pliron_clif_opt::brthread::run_with_opts(&mut opt_f, &cfg, &dt, true);
    assert_eq!(threaded, 7, "all 7 upstream arm miss-edges thread");
    let tables = pliron_clif_opt::eqtree::run_with_opts(&mut opt_f, &pliron_cfg::target::Target::host(), true);
    assert_eq!(tables, 1, "resulting single-pred length chain collapses to 1 br_table");

    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&opt_f, &flags)
        .expect("valid CLIF after brthread_eq + eqtree_table");
    let br_tables = opt_f
        .layout
        .blocks()
        .flat_map(|b| opt_f.layout.block_insts(b))
        .filter(|&i| opt_f.dfg.insts[i].opcode() == Opcode::BrTable)
        .count();
    assert_eq!(br_tables, 1);
}


