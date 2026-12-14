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
    let rem_loads = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Uload16 | Opcode::Sload8))
        .count();
    assert_eq!(rem_loads, 0);
}
