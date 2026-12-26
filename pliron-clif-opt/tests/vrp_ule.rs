//! Regression test for `PLIRON_VRP_ULE=1`:
//! `uextend(ireduce(x)) <=u x`, so a dominating `x <u y` proves
//! `uextend(ireduce(x)) <u y` (and `>=u y` is false), and similarly
//! `band(x, k) <=u x`.

use std::process::Command;

const SRC: &str = r#"
function %sparse_insert(i64, i64) -> i32 {
block0(v0: i64, v1: i64):
    v2 = icmp ult v0, v1
    brif v2, block1, block4
block1:
    v3 = ireduce.i32 v0
    v4 = uextend.i64 v3
    v5 = icmp ult v4, v1
    brif v5, block2, block4
block2:
    v6 = iconst.i64 0xffffffff
    v7 = band v0, v6
    v8 = icmp uge v7, v1
    brif v8, block4, block3
block3:
    v9 = iconst.i32 1
    return v9
block4:
    v10 = iconst.i32 0
    return v10
}
"#;

#[test]
fn vrp_ule_folds_truncated_bounds_check() {
    if std::env::var("PLIRON_VRP_ULE_INNER").is_ok() {
        let on = std::env::var("PLIRON_VRP_ULE").as_deref() == Ok("1");
        let func = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
        let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&func);
        let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(&func, &cfg);
        let mut rs = pliron_clif_opt::ranges::Ranges::new(&func, &cfg);
        let b0 = func.layout.entry_block().unwrap();
        let v1 = func.dfg.block_params(b0)[1];
        let b1 = func.layout.blocks().nth(1).unwrap();
        let b2 = func.layout.blocks().nth(2).unwrap();
        let uext = func
            .dfg
            .first_result(func.layout.block_insts(b1).nth(1).unwrap());
        let masked = func
            .dfg
            .first_result(func.layout.block_insts(b2).nth(1).unwrap());

        if on {
            assert_eq!(
                rs.implied(
                    &func,
                    &dt,
                    cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThan,
                    uext,
                    v1,
                    b1,
                ),
                Some(true),
                "uext(ireduce(v0)) <u v1 must fold to true when v0 <u v1 dominates"
            );
            assert_eq!(
                rs.implied(
                    &func,
                    &dt,
                    cranelift_codegen::ir::condcodes::IntCC::UnsignedGreaterThanOrEqual,
                    masked,
                    v1,
                    b2,
                ),
                Some(false),
                "band(v0, k) >=u v1 must fold to false when v0 <u v1 dominates"
            );
        } else {
            assert_eq!(
                rs.implied(
                    &func,
                    &dt,
                    cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThan,
                    uext,
                    v1,
                    b1,
                ),
                None,
                "PLIRON_VRP_ULE=0 must leave uext(ireduce(v0)) <u v1 unfolded"
            );
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let st = Command::new(&exe)
            .arg("--exact")
            .arg("vrp_ule_folds_truncated_bounds_check")
            .env("PLIRON_VRP_ULE_INNER", "1")
            .env("PLIRON_VRP_ULE", mode)
            .status()
            .unwrap();
        assert!(st.success(), "PLIRON_VRP_ULE={mode} failed");
    }
}
