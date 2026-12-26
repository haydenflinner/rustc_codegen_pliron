//! Regression tests for `clifpeep::x64_sink_loads_to_use`
//! (`PLIRON_X64_LOADSINK_USE`): sinks single-use scalar `notrap` non-volatile
//! simple-address loads immediately before their sole same-block
//! memory-operand-foldable consumer when the effect-free epoch has >= 4 loads
//! and distance >= 8 instructions (the hoisted-load spill regime of unrolled
//! blocks) with no intervening store/call/trap/side-effect.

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

#[test]
fn sinks_hoisted_loads_in_unrolled_multi_load_epoch() {
    let mut func = parse(
        "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = load.i64 notrap v0
            v4 = load.i64 notrap v0+8
            v5 = load.i64 notrap v0+16
            v6 = load.i64 notrap v0+24
            v10 = bxor v1, v2
            v11 = bxor v10, v1
            v12 = bxor v11, v2
            v13 = bxor v12, v1
            v14 = bxor v13, v2
            v15 = bxor v14, v1
            v16 = iadd v15, v3
            v17 = bxor v16, v2
            v18 = iadd v17, v4
            v19 = bxor v18, v1
            v20 = iadd v19, v5
            v21 = bxor v20, v2
            v22 = iadd v21, v6
            return v22
        }",
    );
    let moved = clifpeep::x64_sink_loads_to_use(&mut func);
    assert_eq!(moved, 4, "expected all 4 hoisted loads to sink before their iadd uses");
    verify(&func);
    let b0 = func.layout.entry_block().unwrap();
    let ops: Vec<Opcode> = func
        .layout
        .block_insts(b0)
        .map(|i| func.dfg.insts[i].opcode())
        .collect();
    // Every `Iadd` must now be immediately preceded by its sunk `Load`.
    for (idx, &op) in ops.iter().enumerate() {
        if op == Opcode::Iadd {
            assert_eq!(
                ops[idx - 1],
                Opcode::Load,
                "expected Load immediately before Iadd at {idx}: {ops:?}"
            );
        }
    }
}

#[test]
fn skips_small_epoch_and_non_foldable_consumers() {
    // Only 2 loads in epoch -> stays put (does not perturb short scan/DFA loops).
    let mut two = parse(
        "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = load.i64 notrap v0
            v4 = load.i64 notrap v0+8
            v10 = bxor v1, v2
            v11 = bxor v10, v1
            v12 = bxor v11, v2
            v13 = bxor v12, v1
            v14 = bxor v13, v2
            v15 = bxor v14, v1
            v16 = bxor v15, v2
            v17 = iadd v16, v3
            v18 = iadd v17, v4
            return v18
        }",
    );
    assert_eq!(clifpeep::x64_sink_loads_to_use(&mut two), 0);

    // Store barrier splits epoch -> must not sink across store.
    let mut barred = parse(
        "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = load.i64 notrap v0
            v4 = load.i64 notrap v0+8
            v5 = load.i64 notrap v0+16
            v6 = load.i64 notrap v0+24
            store notrap v1, v0
            v10 = bxor v1, v2
            v11 = bxor v10, v1
            v12 = bxor v11, v2
            v13 = bxor v12, v1
            v14 = bxor v13, v2
            v15 = iadd v14, v3
            v16 = iadd v15, v4
            v17 = iadd v16, v5
            v18 = iadd v17, v6
            return v18
        }",
    );
    assert_eq!(clifpeep::x64_sink_loads_to_use(&mut barred), 0);
}
