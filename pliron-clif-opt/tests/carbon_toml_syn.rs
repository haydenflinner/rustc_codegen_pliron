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

