//! Hot-loop shapes from miniz_oxide's deflate compressor.
//!
//! `compress_inner`'s hash-chain probe tries three candidates with a
//! `for _ in 0..3` counter. rustc emits that counter as a signed,
//! overflow-checked recurrence, so the loop test is `icmp slt`; the
//! counted-loop unroller only recognizes unsigned/equality bounds.
//! Canonicalizing the provably nonnegative counter's test to `ult` lets
//! the general bounded unroller flatten the probe loop.

use cranelift_codegen::ir::{Function, Inst, InstructionData, Opcode};
use cranelift_codegen::ir::condcodes::IntCC;

const THREE_PROBE_COUNTER: &str = "function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = iconst.i32 0
    jump block1(v1)

block1(v2: i32):
    v3 = iconst.i32 3
    v4 = icmp slt v2, v3
    brif v4, block2, block3

block2:
    v5 = iconst.i32 1
    v6, v7 = sadd_overflow.i32 v2, v5
    brif v7, block4, block5

block5:
    jump block1(v6)

block4 cold:
    trap user250

block3:
    return v0
}";

fn parse() -> Function {
    cranelift_reader::parse_functions(THREE_PROBE_COUNTER)
        .unwrap()
        .remove(0)
}

fn verify(f: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn signed_three_probe_counter_becomes_unsigned() {
    unsafe { std::env::set_var("PLIRON_BUNROLL", "1") };
    let mut f = parse();
    verify(&f);
    assert!(pliron_clif_opt::clifpeep::run(&mut f, true) > 0);
    verify(&f);

    let mut saw_unsigned = false;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                ..
            } = f.dfg.insts[i]
                && cond == IntCC::UnsignedLessThan
            {
                saw_unsigned = true;
            }
        }
    }
    assert!(saw_unsigned, "slt was not canonicalized:\n{}", f.display());

}

#[test]
fn negative_or_plain_wrapping_counter_is_not_rewritten() {
    let src = THREE_PROBE_COUNTER.replace(
        "v6, v7 = sadd_overflow.i32 v2, v5",
        "v6 = iadd.i32 v2, v5\n    v7 = iconst.i8 0",
    );
    let mut f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    verify(&f);
    pliron_clif_opt::clifpeep::run(&mut f, true);
    verify(&f);
    assert!(
        f.layout.blocks().any(|b| f.layout.block_insts(b).any(|i: Inst| matches!(
            f.dfg.insts[i],
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::SignedLessThan,
                ..
            }
        ))),
        "wrapping recurrence was rewritten:\n{}",
        f.display()
    );
}

/// The rotated shape the pipeline has when `clifpeep` runs: the first
/// probe enters the body directly, the increment is computed there, and
/// the compare in the latch header relays it back to the loop header.
const ROTATED_THREE_PROBE_COUNTER: &str = "function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = iconst.i32 0
    jump block2(v1)

block2(v6: i32):
    jump block3

block3:
    v7 = iconst.i32 1
    v8, v9 = sadd_overflow.i32 v6, v7
    brif v9, block5, block4

block4:
    jump block1(v8)

block1(v2: i32):
    v3 = iconst.i32 3
    v4 = icmp slt v2, v3
    brif v4, block2(v2), block6

block5 cold:
    trap user250

block6:
    return v0
}";

#[test]
fn rotated_signed_probe_counter_becomes_unsigned() {
    let mut f = cranelift_reader::parse_functions(ROTATED_THREE_PROBE_COUNTER)
        .unwrap()
        .remove(0);
    verify(&f);
    assert!(pliron_clif_opt::clifpeep::run(&mut f, true) > 0);
    verify(&f);
    assert!(
        f.layout.blocks().any(|b| f.layout.block_insts(b).any(|i| matches!(
            f.dfg.insts[i],
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::UnsignedLessThan,
                ..
            }
        ))),
        "rotated slt was not canonicalized:\n{}",
        f.display()
    );
}

#[test]
fn unchecked_overflow_flag_is_not_rewritten() {
    // If the overflow flag does not control a trap, the sum is merely
    // wrapping arithmetic and the nonnegative induction proof is void.
    let src = THREE_PROBE_COUNTER.replace("    brif v7, block4, block5", "    jump block5");
    let mut f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    verify(&f);
    pliron_clif_opt::clifpeep::run(&mut f, true);
    verify(&f);
    assert!(
        f.layout.blocks().any(|b| f.layout.block_insts(b).any(|i| matches!(
            f.dfg.insts[i],
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::SignedLessThan,
                ..
            }
        ))),
        "unchecked recurrence was rewritten:\n{}",
        f.display()
    );
}
