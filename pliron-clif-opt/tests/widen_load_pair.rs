//! Unit tests for `loadfwd::widen_narrow_load_pairs` (`PLIRON_WIDEN_LOAD_PAIR=1`).

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::loadfwd;

fn count_loads(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(
                func.dfg.insts[i].opcode(),
                Opcode::Load | Opcode::Uload32
            ) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn widens_uload32_plus_load64_across_sole_pred_brif() {
    let clif = r#"
function u0:0() -> i64 {
    ss0 = explicit_slot 24, align = 8
block0:
    v0 = stack_addr.i64 ss0
    v1 = uload32 notrap v0+16
    v2 = iconst.i64 4294967295
    v3 = icmp eq v1, v2
    brif v3, block2, block1
block1:
    v4 = stack_addr.i64 ss0
    v5 = load.i64 notrap v4+16
    return v5
block2:
    return v2
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    assert_eq!(count_loads(&func), 2);
    let k = loadfwd::widen_narrow_load_pairs(&mut func);
    assert_eq!(k, 1, "expected 1 widened load pair:\n{}", func.display());
    assert_eq!(count_loads(&func), 1, "expected 1 load left:\n{}", func.display());
}

#[test]
fn refuses_cross_block_if_slot_too_small() {
    let clif = r#"
function u0:0() -> i64 {
    ss0 = explicit_slot 20, align = 8
block0:
    v0 = stack_addr.i64 ss0
    v1 = uload32 notrap v0+16
    v2 = iconst.i64 4294967295
    v3 = icmp eq v1, v2
    brif v3, block2, block1
block1:
    v4 = stack_addr.i64 ss0
    v5 = load.i64 notrap v4+16
    return v5
block2:
    return v2
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let k = loadfwd::widen_narrow_load_pairs(&mut func);
    assert_eq!(k, 0);
    assert_eq!(count_loads(&func), 2);
}

#[test]
fn widens_same_block_pointer_pair() {
    let clif = r#"
function u0:0(i64) -> i64 {
block0(v0: i64):
    v1 = load.i32 notrap v0+8
    v2 = load.i64 notrap v0+8
    v3 = uextend.i64 v1
    v4 = iadd v2, v3
    return v4
}
"#;
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let k = loadfwd::widen_narrow_load_pairs(&mut func);
    assert_eq!(k, 1);
    assert_eq!(count_loads(&func), 1);
}
