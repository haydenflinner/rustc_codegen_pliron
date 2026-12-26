//! Regression tests for `PLIRON_SELKNOWN2`: `brif (icmp ne/eq x, 0)` decides
//! `select x, a, b` in the dominated single-predecessor branch regions.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::edgeknown;

const CLIF: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = icmp ne v0, v3
    brif v4, block1, block2
block1:
    v5 = select.i64 v0, v1, v2
    return v5
block2:
    v6 = select.i64 v0, v1, v2
    return v6
}";

#[test]
fn selknown2_folds_select_on_zero_compared_value() {
    if std::env::var_os("SELKNOWN2_CHILD").is_some() {
        let mut func: Function = cranelift_reader::parse_functions(CLIF)
            .expect("parse CLIF")
            .remove(0);
        let k = edgeknown::selects(&mut func);
        let flags = settings::Flags::new(settings::builder());
        verify_function(&func, &flags).expect("CLIF verify");
        let sels = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Select)
            .count();
        let want = std::env::var("PLIRON_SELKNOWN2").unwrap() == "1";
        if want {
            assert!(k >= 2, "expected both selects folded, got k={k}");
            assert_eq!(sels, 0, "expected 0 selects remaining");
        } else {
            assert_eq!(k, 0, "expected 0 selects folded when off");
            assert_eq!(sels, 2, "expected 2 selects remaining when off");
        }
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let st = std::process::Command::new(&exe)
            .args([
                "--exact",
                "selknown2_folds_select_on_zero_compared_value",
                "--nocapture",
            ])
            .env("SELKNOWN2_CHILD", "1")
            .env("PLIRON_SELKNOWN2", val)
            .env("PLIRON_SELKNOWN_COND", "0")
            .status()
            .unwrap();
        assert!(st.success(), "child failed for PLIRON_SELKNOWN2={val}");
    }
}
