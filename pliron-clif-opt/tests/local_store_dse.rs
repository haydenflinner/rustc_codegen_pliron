//! Unit tests for `dse::local_redundant_stores` (`PLIRON_LOCAL_STORE_DSE=1`).

use cranelift_codegen::ir::Function;
use cranelift_codegen::ir::Opcode;
use pliron_clif_opt::dse;

fn count_stores(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(
                func.dfg.insts[i].opcode(),
                Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32
            ) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn push_u16_collapses_four_stores_to_one() {
    let clif = r#"
function u0:0(i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = ireduce.i8 v0
    v5 = ireduce.i8 v1
    v6 = iadd v4, v5
    v7 = ireduce.i8 v2
    v8 = isub v6, v7
    store notrap v8, v3
    v9 = ireduce.i16 v0
    v10 = ireduce.i16 v1
    v11 = iadd v9, v10
    v12 = ireduce.i16 v2
    v13 = isub v11, v12
    store notrap v13, v3
    v14 = iadd v4, v5
    v15 = isub v14, v7
    store notrap v15, v3
    v16 = iconst.i16 8
    v17 = ushr v13, v16
    v18 = ireduce.i8 v17
    store notrap v18, v3+1
    return
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    assert_eq!(count_stores(&func), 4);
    let removed = dse::local_redundant_stores(&mut func);
    assert_eq!(removed, 3, "expected 3 redundant stores removed:\n{}", func.display());
    assert_eq!(count_stores(&func), 1, "expected 1 strh left:\n{}", func.display());
}

#[test]
fn commutative_iadd_kills_duplicate_tail_store() {
    let clif = r#"
function u0:0(i64, i64, i32, i32) {
block0(v0: i64, v1: i64, v2: i32, v3: i32):
    v4 = iconst.i64 -4
    v5 = iadd.i64 v1, v4
    v6 = iadd.i64 v0, v5
    store notrap v2, v6
    v7 = iadd.i64 v1, v0
    store notrap v3, v7-4
    return
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let removed = dse::local_redundant_stores(&mut func);
    assert_eq!(removed, 1, "expected duplicate store removed:\n{}", func.display());
    assert_eq!(count_stores(&func), 1);
}

#[test]
fn intervening_load_prevents_elimination() {
    let clif = r#"
function u0:0(i64, i16) -> i8 {
block0(v0: i64, v1: i16):
    v2 = ireduce.i8 v1
    store notrap v2, v0
    v3 = load.i8 notrap v0
    store notrap v1, v0
    return v3
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let removed = dse::local_redundant_stores(&mut func);
    assert_eq!(removed, 0);
    assert_eq!(count_stores(&func), 2);
}

#[test]
fn big_endian_wide_store_blocks_rule_b() {
    let clif = r#"
function u0:0(i64, i16) {
block0(v0: i64, v1: i16):
    store notrap big v1, v0
    v2 = ireduce.i8 v1
    store notrap v2, v0
    return
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let removed = dse::local_redundant_stores(&mut func);
    assert_eq!(removed, 0);
    assert_eq!(count_stores(&func), 2);
}

#[test]
fn partial_overwrite_invalidates_rule_b() {
    let clif = r#"
function u0:0(i64, i16, i8) {
block0(v0: i64, v1: i16, v2: i8):
    store notrap v1, v0
    store notrap v2, v0
    v3 = ireduce.i8 v1
    store notrap v3, v0
    return
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let removed = dse::local_redundant_stores(&mut func);
    // `store v2, v0` overwrites byte 0 (invalidating `v1`), and then
    // `store v3, v0` overwrites `v2` (Rule A), leaving `v1` and `v3`.
    assert_eq!(removed, 1, "expected only store v2 removed:\n{}", func.display());
    assert_eq!(count_stores(&func), 2);
}
