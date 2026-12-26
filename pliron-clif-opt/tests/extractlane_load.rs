//! Regression tests for `clifpeep::extractlane_load` (`PLIRON_EXTRACTLANE_LOAD`):
//! splits a 128-bit `notrap` non-volatile little-endian vector `Load` whose
//! only uses (optionally through 128-bit little-endian `Bitcast`s) are
//! `Extractlane`s of at most 2 distinct 32/64-bit lanes into scalar `Load`s
//! placed at the original load site (preserving memory ordering).

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::clifpeep;

fn parse(clif: &str) -> Function {
    cranelift_reader::parse_functions(clif)
        .expect("parse CLIF")
        .remove(0)
}

fn verify(func: &Function) {
    let flags = settings::Flags::new(settings::builder());
    verify_function(func, &flags).expect("CLIF verify");
}

fn count_op(func: &Function, op: Opcode) -> usize {
    func.layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .filter(|&i| func.dfg.insts[i].opcode() == op)
        .count()
}

#[test]
fn splits_i64x2_extracts_at_load_site_preserving_store_order() {
    let mut func = parse(
        "function %f(i64, i64) -> i64 {
        block0(v0: i64, v1: i64):
            v2 = load.i64x2 notrap v0
            store notrap v1, v0
            v3 = extractlane v2, 0
            v4 = extractlane v2, 1
            v5 = iadd v3, v4
            return v5
        }",
    );
    let n = clifpeep::extractlane_load(&mut func);
    assert_eq!(n, 1, "expected 1 vector load split");
    verify(&func);
    assert_eq!(count_op(&func, Opcode::Extractlane), 0);
    assert_eq!(count_op(&func, Opcode::Load), 2);
    // Both scalar loads must stay BEFORE the intervening store!
    let b0 = func.layout.entry_block().unwrap();
    let ops: Vec<Opcode> = func
        .layout
        .block_insts(b0)
        .map(|i| func.dfg.insts[i].opcode())
        .collect();
    let store_pos = ops.iter().position(|&o| o == Opcode::Store).unwrap();
    let last_load = ops.iter().rposition(|&o| o == Opcode::Load).unwrap();
    assert!(
        last_load < store_pos,
        "scalar loads must remain ahead of intervening store: {ops:?}"
    );
}

#[test]
fn splits_through_little_endian_bitcast_and_drops_bitcast() {
    let mut func = parse(
        "function %f(i64) -> i32 {
        block0(v0: i64):
            v1 = load.i64x2 notrap v0
            v2 = bitcast.i32x4 little v1
            v3 = extractlane v2, 1
            v4 = extractlane v2, 3
            v5 = iadd v3, v4
            return v5
        }",
    );
    let n = clifpeep::extractlane_load(&mut func);
    assert_eq!(n, 1);
    verify(&func);
    assert_eq!(count_op(&func, Opcode::Extractlane), 0);
    assert_eq!(count_op(&func, Opcode::Bitcast), 0);
    assert_eq!(count_op(&func, Opcode::Load), 2);
}

#[test]
fn skips_three_distinct_lanes_and_vector_users() {
    let mut three = parse(
        "function %f(i64) -> i32 {
        block0(v0: i64):
            v1 = load.i32x4 notrap v0
            v2 = extractlane v1, 0
            v3 = extractlane v1, 1
            v4 = extractlane v1, 2
            v5 = iadd v2, v3
            v6 = iadd v5, v4
            return v6
        }",
    );
    assert_eq!(clifpeep::extractlane_load(&mut three), 0);

    let mut vec_use = parse(
        "function %f(i64, i64x2) -> i64 {
        block0(v0: i64, v1: i64x2):
            v2 = load.i64x2 notrap v0
            v3 = iadd v2, v1
            v4 = extractlane v2, 0
            v5 = extractlane v3, 1
            v6 = iadd v4, v5
            return v6
        }",
    );
    assert_eq!(clifpeep::extractlane_load(&mut vec_use), 0);
}

#[test]
fn env_gate_controls_clifpeep_run() {
    if std::env::var_os("EXLOAD_CHILD").is_some() {
        let mut func = parse(
            "function %f(i64) -> i64 {
            block0(v0: i64):
                v1 = load.i64x2 notrap v0
                v2 = extractlane v1, 0
                v3 = extractlane v1, 1
                v4 = iadd v2, v3
                return v4
            }",
        );
        clifpeep::run(&mut func, true);
        verify(&func);
        let want = std::env::var("PLIRON_EXTRACTLANE_LOAD").unwrap() == "1";
        let ex = count_op(&func, Opcode::Extractlane);
        assert_eq!(
            ex == 0,
            want,
            "expected extractlane eliminated={want}, got {ex} remaining"
        );
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let st = std::process::Command::new(&exe)
            .args(["--exact", "env_gate_controls_clifpeep_run", "--nocapture"])
            .env("EXLOAD_CHILD", "1")
            .env("PLIRON_EXTRACTLANE_LOAD", val)
            .status()
            .unwrap();
        assert!(st.success(), "child failed for PLIRON_EXTRACTLANE_LOAD={val}");
    }
}
