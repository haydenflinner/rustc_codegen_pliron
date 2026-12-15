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

#[test]
fn vrp_late_folds_taildup_dominated_range_compare_and_brif_in_one_pass() {
    use pliron_clif_opt::pipeline::Analysis;

    let clif = r#"
function u0:0(i8) -> i64 fast {
block0(v0: i8):
    v1 = iconst.i8 34
    v2 = icmp uge v0, v1
    brif v2, block1, block3

block1:
    v3 = iconst.i8 32
    v4 = icmp ult v0, v3
    brif v4, block3, block2

block2:
    v5 = iconst.i64 1
    return v5

block3:
    v6 = iconst.i64 0
    return v6
}
"#;
    // Legacy `vrp` (`fold_brif_same_pass = false`): folds `v4` to `0`, leaves `brif v4`.
    let mut base_f = parse_functions(clif).expect("parse").remove(0);
    assert_eq!(
        pliron_clif_opt::vrp::run_with_opts(
            &mut base_f,
            &mut Analysis::default(),
            &Default::default(),
            false
        ),
        1
    );
    let base_brifs = base_f
        .layout
        .blocks()
        .flat_map(|b| base_f.layout.block_insts(b))
        .filter(|&i| base_f.dfg.insts[i].opcode() == Opcode::Brif)
        .count();
    assert_eq!(base_brifs, 2, "legacy vrp leaves same-block brif unfolded");

    // `PLIRON_VRP_LATE=1` (`fold_brif_same_pass = true`): folds both `v4` and `brif v4` -> `jump block2`.
    let mut opt_f = parse_functions(clif).expect("parse").remove(0);
    assert_eq!(
        pliron_clif_opt::vrp::run_with_opts(
            &mut opt_f,
            &mut Analysis::default(),
            &Default::default(),
            true
        ),
        2
    );
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&opt_f, &flags)
        .expect("valid CLIF after vrp_late");
    let opt_brifs = opt_f
        .layout
        .blocks()
        .flat_map(|b| opt_f.layout.block_insts(b))
        .filter(|&i| opt_f.dfg.insts[i].opcode() == Opcode::Brif)
        .count();
    assert_eq!(opt_brifs, 1);
}

#[test]
fn brthread_param_threads_write_toml_value_quote_and_range_loop() {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;

    // Exact loop CFG of `toml_write::string::write_toml_value::<String>`:
    // - `block45` (`byte == 34`, `next_q <= max_q`) enters `block49(next_q)`
    // - `block49(q)` tests `byte >= 34` -> `block532(q)` (with `symbol_value` on untaken `== 92` arm)
    //   -> `block533` (`brif is_quote, block40(next_i, q), block51`)
    // - `block51` tests `byte < 32` -> `block61` (`byte == 127` -> `block40(next_i, q)`).
    let clif = r#"
function u0:0(i64, i64, i32) -> i64 fast {
    gv0 = symbol colocated u1:0

block0(v0: i64, v1: i64, v2: i32):
    v3 = iconst.i64 0
    v4 = iconst.i32 0
    jump block40(v3, v4)

block40(v10: i64, v11: i32):
    v12 = icmp eq v10, v1
    v90 = iconst.i64 0
    brif v12, block43(v90, v90), block42

block42:
    v13 = iconst.i64 1
    v14 = iadd v10, v13
    v15 = iadd v0, v10
    v16 = load.i8 notrap v15
    v17 = iconst.i8 34
    v18 = icmp eq v16, v17
    v19 = iconst.i32 0
    brif v18, block45, block49(v19)

block45:
    v20 = iconst.i32 1
    v21 = iadd v11, v20
    v22 = icmp slt v2, v21
    v23 = symbol_value.i64 gv0
    v24 = iconst.i64 2
    brif v22, block43(v23, v24), block49(v21)

block49(v30: i32):
    v31 = iconst.i8 34
    v32 = icmp uge v16, v31
    brif v32, block532(v30), block531

block532(v40: i32):
    v41 = iconst.i64 2
    v42 = iconst.i8 92
    v43 = symbol_value.i64 gv0
    v44 = icmp eq v16, v42
    brif v44, block43(v43, v41), block533

block533:
    brif v18, block40(v14, v40), block51

block531:
    v50 = iconst.i8 12
    v51 = icmp uge v16, v50
    brif v51, block51, block534

block534:
    v52 = iconst.i8 8
    v53 = icmp uge v16, v52
    v54 = iconst.i64 2
    v55 = symbol_value.i64 gv0
    brif v53, block43(v55, v54), block51

block51:
    v60 = iconst.i64 0
    v61 = iconst.i8 32
    v62 = icmp ult v16, v61
    brif v62, block43(v60, v60), block61

block61:
    v70 = iconst.i64 0
    v71 = iconst.i8 127
    v72 = icmp eq v16, v71
    brif v72, block43(v70, v70), block40(v14, v30)

block43(v80: i64, v81: i64):
    v82 = iadd v80, v81
    return v82
}
"#;
    // Without `PLIRON_BRTHREAD_PARAM`: 0 edges thread (`block49` has a param and `block51` needs URange).
    let mut base_f = parse_functions(clif).expect("parse").remove(0);
    let cfg = ControlFlowGraph::with_function(&base_f);
    let mut dt = DominatorTree::new();
    dt.compute(&base_f, &cfg);
    assert_eq!(
        pliron_clif_opt::brthread::run_with_full(&mut base_f, &cfg, &dt, true, false),
        0
    );

    // With `PLIRON_BRTHREAD_PARAM=1` (2 rounds, matching `s_brthread`):
    // - Round 1 threads `block45 -> block40(v14, v21)`, `block533 -> block61`, `block534 -> block43` (3 edges).
    // - Round 2 threads `block532 -> block61` (deleting `block533`!) and `block51 -> block40(v14, v30)` (2 edges).
    let mut opt_f = parse_functions(clif).expect("parse").remove(0);
    let mut total = 0;
    for _ in 0..2 {
        let cfg = ControlFlowGraph::with_function(&opt_f);
        let mut dt = DominatorTree::new();
        dt.compute(&opt_f, &cfg);
        let k = pliron_clif_opt::brthread::run_with_full(&mut opt_f, &cfg, &dt, true, true);
        if k == 0 {
            break;
        }
        total += k;
    }
    assert_eq!(total, 5, "all 5 redundant quote/range re-test edges thread across 2 rounds");
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&opt_f, &flags)
        .expect("valid CLIF after brthread_param");
    let blocks_left = opt_f.layout.blocks().count();
    let orig_blocks = base_f.layout.blocks().count();
    assert_eq!(
        blocks_left,
        orig_blocks - 1,
        "block533 (redundant quote flag re-test) must become unreachable and be deleted"
    );
}

#[test]
fn licm_extload_hoists_uload8_range_bounds_at_end_of_12b_closure_env() {
    use pliron_clif_opt::licm::{self, LicmOpts};
    use pliron_clif_opt::pipeline::Analysis;
    use rustc_hash::{FxHashMap, FxHashSet};

    // Exact post-egraph scan-loop shape of `winnow::token::take_till1` in `toml_edit`:
    // - `v2` (`env_ptr`) is a 12-byte read-only `noalias` closure environment (`deref = (12, false)`).
    // - Inside the guarded scan arm `block3`, `uload8.i32 notrap v2+10` and `uload8.i32 notrap v2+11`
    //   load the last `RangeInclusive<u8>` bounds (`+11` is 1 byte from the end of the 12B env,
    //   so `11 + 1 <= 12` holds for memory width `I8` whereas `11 + 4 <= 12` would fail on result `I32`).
    // - Also includes `uload8.i32 notrap v2+12` (1 byte past the 12B deref bound) in a never-taken
    //   arm `block4`, verifying LICM refuses out-of-bounds speculative extending loads!
    let clif = r#"
function u0:0(i64, i64, i64) -> i64 fast {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3)

block1(v10: i64):
    v11 = icmp eq v10, v1
    brif v11, block5(v10), block2

block2:
    v12 = iadd v0, v10
    v13 = uload8.i32 notrap v12
    v14 = iconst.i32 34
    v15 = icmp eq v13, v14
    brif v15, block4, block3

block3:
    v20 = uload8.i32 notrap v2+10
    v21 = uload8.i32 notrap v2+11
    v22 = icmp uge v13, v20
    v23 = icmp ule v13, v21
    v24 = band v22, v23
    v25 = iconst.i64 1
    v26 = iadd v10, v25
    brif v24, block5(v10), block1(v26)

block4:
    v30 = uload8.i32 notrap v2+12
    v31 = icmp eq v13, v30
    v32 = iconst.i64 1
    v33 = iadd v10, v32
    brif v31, block5(v10), block1(v33)

block5(v40: i64):
    return v40
}
"#;

    let run_case = |extload: bool| {
        let mut f = parse_functions(clif).expect("parse").remove(0);
        let entry = f.layout.entry_block().unwrap();
        let env_ptr = f.dfg.block_params(entry)[2];
        let mut noalias = FxHashSet::default();
        noalias.insert(env_ptr);
        let mut deref = FxHashMap::default();
        deref.insert(env_ptr, (12u64, false));

        let hoisted = licm::with_extload_for_test(extload, || {
            licm::run(
                &mut f,
                &mut Analysis::default(),
                &noalias,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                false,
                LicmOpts::default(),
            )
        });
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verifier::verify_function(&f, &flags).expect("valid CLIF after licm");
        let entry_extloads = f
            .layout
            .block_insts(entry)
            .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Uload8)
            .count();
        (hoisted, entry_extloads)
    };

    // Baseline (`PLIRON_LICM_EXTLOAD=0`): only `iconst`s hoist, 0 `uload8`s leave the loop.
    let (_base_h, base_entry_loads) = run_case(false);
    assert_eq!(
        base_entry_loads, 0,
        "without PLIRON_LICM_EXTLOAD, extending uload8 range-bound loads stay inside the scan loop"
    );

    // With `PLIRON_LICM_EXTLOAD=1`: `v2+10` and `v2+11` hoist to `block0`, while out-of-bounds `v2+12` stays put!
    let (_opt_h, opt_entry_loads) = run_case(true);
    assert_eq!(
        opt_entry_loads, 2,
        "exactly the two in-bounds uload8 loads (v2+10, v2+11) hoist to the preheader"
    );
}

#[test]
fn licm_extcap_bounds_native_extending_load_hoists_by_target_int_regs() {
    use pliron_cfg::target::Target;
    use pliron_clif_opt::licm::{self, LicmOpts};
    use pliron_clif_opt::pipeline::Analysis;
    use rustc_hash::{FxHashMap, FxHashSet};

    let clif = r#"
function u0:0(i64, i64, i64) -> i64 fast {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3)

block1(v10: i64):
    v11 = icmp eq v10, v1
    brif v11, block4(v10), block2

block2:
    v12 = iadd v0, v10
    v13 = uload8.i32 notrap v12
    v20 = uload8.i32 notrap v2+0
    v21 = uload8.i32 notrap v2+1
    v22 = uload8.i32 notrap v2+2
    v23 = uload8.i32 notrap v2+3
    v24 = uload8.i32 notrap v2+4
    v25 = uload8.i32 notrap v2+5
    v26 = uload8.i32 notrap v2+6
    v27 = uload8.i32 notrap v2+7
    v28 = uload8.i32 notrap v2+8
    v30 = icmp eq v13, v20
    v31 = icmp eq v13, v21
    v32 = icmp eq v13, v22
    v33 = icmp eq v13, v23
    v34 = icmp eq v13, v24
    v35 = icmp eq v13, v25
    v36 = icmp eq v13, v26
    v37 = icmp eq v13, v27
    v38 = icmp eq v13, v28
    v40 = bor v30, v31
    v41 = bor v40, v32
    v42 = bor v41, v33
    v43 = bor v42, v34
    v44 = bor v43, v35
    v45 = bor v44, v36
    v46 = bor v45, v37
    v47 = bor v46, v38
    brif v47, block4(v10), block3

block3:
    v50 = iconst.i64 1
    v51 = iadd v10, v50
    jump block1(v51)

block4(v60: i64):
    return v60
}
"#;

    let run_case = |extcap: bool, target: Target| {
        let mut f = parse_functions(clif).expect("parse").remove(0);
        let entry = f.layout.entry_block().unwrap();
        let env_ptr = f.dfg.block_params(entry)[2];
        let mut noalias = FxHashSet::default();
        noalias.insert(env_ptr);
        let mut deref = FxHashMap::default();
        deref.insert(env_ptr, (16u64, false));

        licm::with_extload_for_test(true, || {
            licm::with_extcap_for_test(extcap, || {
                licm::run(
                    &mut f,
                    &mut Analysis::default(),
                    &noalias,
                    &FxHashSet::default(),
                    &deref,
                    &FxHashMap::default(),
                    &FxHashMap::default(),
                    &FxHashSet::default(),
                    &FxHashMap::default(),
                    &FxHashMap::default(),
                    &pliron::cols::ColMap::default(),
                    &FxHashMap::default(),
                    &FxHashMap::default(),
                    false,
                    LicmOpts {
                        press_off: target.is_wasm(),
                        int_regs: target.int_regs_alloc().map(|(n, _)| n),
                        ..Default::default()
                    },
                )
            })
        });
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verifier::verify_function(&f, &flags).expect("valid CLIF after licm");
        f.layout
            .block_insts(entry)
            .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Uload8)
            .count()
    };

    assert_eq!(
        run_case(false, Target::x86_64()),
        9,
        "without PLIRON_LICM_EXTCAP, all 9 extending loads hoist on x86_64"
    );
    assert_eq!(
        run_case(true, Target::x86_64()),
        5,
        "with PLIRON_LICM_EXTCAP=1, x86_64 (14 allocatable GPRs) caps extending-load hoists at 5"
    );
    assert_eq!(
        run_case(true, Target::aarch64()),
        9,
        "aarch64 (27 allocatable GPRs -> cap 9) hoists all 9 extending loads"
    );
    assert_eq!(
        run_case(true, Target::wasm32()),
        9,
        "wasm32 has no GPR cap and hoists all 9 extending loads"
    );
}

/// `str::chars()`: a continuation byte is `*iter.next().unwrap_unchecked()`.
/// `next` is `if p == end { None } else { Some(p) }`, and after jumpthread
/// the `unwrap_unchecked` test is that same compare: the `None` edge runs
/// straight into the `unreachable` trap. Dropping only the trap edge (what
/// native did) leaves `p == end ? null : p` in front of the load, which
/// ifconv turns into a `cmov` per byte; threading the constant edge into
/// the trap takes the `p == end` branch away with it.
#[test]
fn unreach_phi_folds_the_end_test_of_an_unwrap_unchecked_slice_next() {
    use pliron_clif_opt::unreach;

    let clif = r#"
function u0:0(i64, i64) -> i64 fast {
block0(v0: i64, v1: i64):
    v2 = icmp eq v0, v1
    brif v2, block2, block1

block1:
    v3 = iconst.i64 1
    v4 = iadd v0, v3
    jump block3(v0, v4)

block2:
    v5 = iconst.i64 0
    jump block3(v5, v0)

block3(v6: i64, v7: i64):
    v8 = iconst.i64 0
    v9 = iconst.i64 1
    v10 = select v2, v8, v9
    v11 = ireduce.i8 v10
    v12 = iconst.i8 1
    v13 = band v11, v12
    brif v13, block4, block5

block5 cold:
    trap user2

block4:
    v14 = load.i8 notrap v6
    v15 = uextend.i64 v14
    v16 = iadd v15, v7
    return v16
}
"#;
    let brifs = |f: &cranelift_codegen::ir::Function| {
        f.layout
            .blocks()
            .filter(|&b| {
                f.layout
                    .last_inst(b)
                    .is_some_and(|t| f.dfg.insts[t].opcode() == Opcode::Brif)
            })
            .count()
    };
    // The edge-drop alone: the trap test goes, the `p == end` branch stays.
    let mut plain = parse_functions(clif).expect("parse").remove(0);
    assert_eq!(unreach::run_with(&mut plain, false, false), 1);
    assert_eq!(brifs(&plain), 1);
    // With the threading the `None` edge is unreachable too, and so is the
    // branch that chose it.
    let mut phi = parse_functions(clif).expect("parse").remove(0);
    assert!(unreach::run_with(&mut phi, false, true) >= 2);
    assert_eq!(brifs(&phi), 0);
    cranelift_codegen::verify_function(
        &phi,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .expect("verifier");

    // Who gets which half: wasm both; native neither unless asked, and the
    // `_X64` knob only on x86-64; `PLIRON_UNREACH_PHI=0` wins everywhere.
    fn on<'a>(set: &'a [&'a str]) -> impl Fn(&str) -> bool + 'a {
        move |k| set.iter().any(|s| *s == k)
    }
    let base = ["PLIRON_UNREACH_PHI"];
    assert_eq!(unreach::modes(true, false, on(&base)), (true, true));
    assert_eq!(unreach::modes(false, true, on(&base)), (false, false));
    let x64 = ["PLIRON_UNREACH_PHI", "PLIRON_UNREACH_PHI_X64"];
    assert_eq!(unreach::modes(false, true, on(&x64)), (false, true));
    assert_eq!(unreach::modes(false, false, on(&x64)), (false, false));
    let native = ["PLIRON_UNREACH_PHI", "PLIRON_UNREACH_PHI_NATIVE"];
    assert_eq!(unreach::modes(false, false, on(&native)), (false, true));
    assert_eq!(unreach::modes(false, true, on(&["PLIRON_UNREACH_PHI_X64"])), (false, false));
    assert_eq!(unreach::modes(true, false, on(&[])), (true, false));
    let fold = ["PLIRON_UNREACH_FOLD_NATIVE"];
    assert_eq!(unreach::modes(false, true, on(&fold)), (true, false));
}

/// `HashMap::get` on a hit: `find` hands back `Option<Bucket>` (the bucket
/// pointer or 0), `bucket.as_ptr()` is that pointer minus one element and
/// `&(*p).1` adds the field offset, and the caller tests the `Option<&V>`
/// it gets against null. The base of the two offsets is the join of a
/// pointer and 0, so no proof that starts at the base says the result is
/// non-null. None is needed: `derived` says the offset is null only if its
/// base is, and `b + 8` and `b` are not both 0. hashbrown_100k kept
/// `lea; cmp; je` on every hit.
#[test]
fn nn_koff_folds_the_null_test_of_a_constant_offset_of_its_recorded_base() {
    use cranelift_codegen::ir::{Function, Value};
    use pliron_clif_opt::diffcheck::{Config, Facts, check};
    use rustc_hash::FxHashSet;

    // v5 is the `Option<Bucket>`. block3 tests `&(*bucket.sub(1)).1` (v9,
    // recorded base v7), block5 an offset by a run-time index (v13), block7
    // a constant offset with no mark (v18), block9 a marked constant offset
    // whose recorded base (v0) is not the value the constant is added to.
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    brif v1, block1, block2
block1:
    jump block3(v0)
block2:
    v3 = iconst.i64 0
    jump block3(v3)
block3(v5: i64):
    v6 = iconst.i64 -16
    v7 = iadd v5, v6
    v8 = iconst.i64 8
    v9 = iadd v7, v8
    v10 = iconst.i64 0
    v11 = icmp eq v9, v10
    brif v11, block4, block5
block4:
    v12 = iconst.i64 7
    return v12
block5:
    v13 = iadd.i64 v0, v2
    v14 = iconst.i64 0
    v15 = icmp eq v13, v14
    brif v15, block6, block7
block6:
    v16 = iconst.i64 8
    return v16
block7:
    v17 = iconst.i64 24
    v18 = iadd.i64 v0, v17
    v19 = iconst.i64 0
    v20 = icmp eq v18, v19
    brif v20, block8, block9
block8:
    v21 = iconst.i64 9
    return v21
block9:
    v22 = iadd.i64 v0, v2
    v23 = iconst.i64 32
    v24 = iadd v22, v23
    v25 = iconst.i64 0
    v26 = icmp eq v24, v25
    brif v26, block10, block11
block10:
    v27 = iconst.i64 10
    return v27
block11:
    return v9
}";
    let v = Value::from_u32;
    let icmp_on = |f: &Function, x: Value| {
        f.layout
            .blocks()
            .flat_map(|b| f.layout.block_insts(b))
            .any(|i| f.dfg.insts[i].opcode() == Opcode::Icmp && f.dfg.inst_args(i).contains(&x))
    };
    let run = |mode: u8| {
        let before = parse_functions(src).expect("parse").remove(0);
        let mut after = before.clone();
        // One value is known non-null (the fixpoint is skipped with none),
        // and it is not on any chain the tests walk.
        let nonnull: FxHashSet<Value> = [v(1)].into_iter().collect();
        let mut derived = pliron_clif_opt::vmap::VMap::default();
        derived.insert(v(7), v(5));
        derived.insert(v(9), v(7));
        derived.insert(v(13), v(0));
        derived.insert(v(24), v(0));
        let facts_derived = derived.clone();
        pliron_clif_opt::jumpthread::with_nn_koff_for_test(mode, || {
            pliron_clif_opt::jumpthread::run(&mut after, &nonnull, &mut derived, u32::MAX)
        });
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verifier::verify_function(&after, &flags).expect("valid CLIF");
        let mut facts = Facts::default();
        facts.derived = Some(&facts_derived);
        if let Err(m) = check(&before, &after, &facts, &Config::default()) {
            panic!("{m}\n{}", after.display());
        }
        after
    };
    let off = run(0);
    assert!(icmp_on(&off, v(9)), "without the rule the hit keeps its null test:\n{}", off.display());
    for mode in [1, 2] {
        let on = run(mode);
        assert!(!icmp_on(&on, v(9)), "mode {mode}: the hit's null test folds:\n{}", on.display());
        // An offset that may be 0 says nothing about a base that may be
        // null; a constant offset with no mark is plain arithmetic; and a
        // constant added to anything but the recorded base proves nothing
        // (`derived` has `v24` null only if `v0` is: `v0 = 0, v2 = -32`).
        assert!(icmp_on(&on, v(13)), "mode {mode}:\n{}", on.display());
        assert!(icmp_on(&on, v(18)), "mode {mode}:\n{}", on.display());
        assert!(icmp_on(&on, v(24)), "mode {mode}:\n{}", on.display());
    }
}
