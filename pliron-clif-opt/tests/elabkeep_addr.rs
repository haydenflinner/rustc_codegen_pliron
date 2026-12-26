//! Hoisted `iadd`/`isub(base, iconst)` base pointers keep their out-of-loop
//! placement across call-free loops (`PLIRON_ELABKEEP_ADDR=1`, opt-in;
//! vendored Cranelift, `Elaborator::keep_out_of_loop`).
//!
//! With `PLIRON_ELABPOP=1`, a loop whose exit block precedes a body block in
//! domtree preorder pops its loop stack entry early. The `iconst` operand of
//! a hoisted `v_base + 280` / `v_base + 354` is then elaborated inside the
//! body block, which trips `ELABKEEP`'s operand-in-loop rule and sinks the
//! `iadd` back into the loop (in `csv_core::reader::Reader::read_record`,
//! adding `add x20, x0, #0x118` / `#0x162` before `[x20, x_idx]` byte loads).
//! `PLIRON_ELABKEEP_ADDR=1` excludes `iconst` operands from that rule in
//! call-free loops and clones any non-dominating `iconst` into the hoist
//! block (setting `value_to_best_value[nv]` and cloning the hoisted inst so
//! the egraph's original node is never overwritten in place).
//!
//! The knob is read once per process (`OnceLock`), so this binary sets it
//! before its first compile and every test here runs with it on.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Block, Function, InstructionData, Opcode};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};

fn isa() -> std::sync::Arc<dyn TargetIsa> {
    // SAFETY: every test sets the same value before any compile reads it;
    // nothing else in this binary reads the env.
    unsafe {
        if std::env::var_os("PLIRON_ELABKEEP_ADDR").is_none() {
            std::env::set_var("PLIRON_ELABKEEP_ADDR", "1");
        }
        std::env::set_var("PLIRON_ELABPOP", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(flags)
        .unwrap()
}

/// Preheader `block2` computes `v30 = v0 + 280` and `v31 = v0 + 354` (two
/// table base pointers inside a struct `&mut self`). Header `block3`
/// branches to exit `block5` (visited before `block4` in domtree preorder,
/// so `PLIRON_ELABPOP=1` pops the loop stack early) or body `block4`, which
/// indexes both tables by `v16`. Without `PLIRON_ELABKEEP_ADDR=1`, the
/// `iadd`s with `280` and `354` sink into `block4`.
const CALL_FREE_SCAN: &str = "
function %f(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v10 = load.i64 v0
    v11 = load.i64 v0+8
    v12 = icmp ult v10, v11
    brif v12, block2(v10, v11), block1

block1:
    jump block2(v11, v10)

block2(v13: i64, v14: i64):
    v3 = iconst.i64 0
    v20 = iconst.i64 280
    v30 = iadd v0, v20
    v21 = iconst.i64 354
    v31 = iadd v0, v21
    brif v14, block3(v13, v3), block5(v3)

block3(v15: i64, v16: i64):
    v17 = load.i8 v15
    v18 = uextend.i64 v17
    v50 = iconst.i64 70
    v19 = icmp ult v18, v50
    brif v19, block4, block6(v16)

block6(v26: i64):
    jump block5(v26)

block4:
    v40 = iadd v30, v18
    v41 = load.i8 v40
    v42 = iadd v31, v18
    v43 = load.i8 v42
    v44 = iadd v41, v43
    v45 = uextend.i64 v44
    v46 = iadd v16, v45
    v51 = iconst.i64 1
    v47 = iadd v15, v51
    v48 = icmp ne v47, v14
    brif v48, block3(v47, v46), block5(v46)

block5(v25: i64):
    return v25
}";

/// Same shape, plus a `call` inside the loop body `block4`: `call_loops`
/// stops `PLIRON_ELABKEEP_ADDR` from keeping `iadd(base, iconst)` live
/// across the call.
const CALLING_LOOP: &str = "
function %g(i64, i64, i64) -> i64 apple_aarch64 {
    fn0 = colocated %callee(i64) -> i64 apple_aarch64
block0(v0: i64, v1: i64, v2: i64):
    v10 = load.i64 v0
    v11 = load.i64 v0+8
    v12 = icmp ult v10, v11
    brif v12, block2(v10, v11), block1

block1:
    jump block2(v11, v10)

block2(v13: i64, v14: i64):
    v3 = iconst.i64 0
    v20 = iconst.i64 280
    v30 = iadd v0, v20
    brif v14, block3(v13, v3), block5(v3)

block3(v15: i64, v16: i64):
    v17 = load.i8 v15
    v18 = uextend.i64 v17
    v50 = iconst.i64 70
    v19 = icmp ult v18, v50
    brif v19, block4, block5(v16)

block4:
    v40 = iadd v30, v18
    v41 = load.i8 v40
    v42 = uextend.i64 v41
    v43 = call fn0(v42)
    v46 = iadd v16, v43
    v51 = iconst.i64 1
    v47 = iadd v15, v51
    v48 = icmp ne v47, v14
    brif v48, block3(v47, v46), block5(v46)

block5(v25: i64):
    return v25
}";

fn find_add_imm_blocks(f: &Function, imm: i64) -> Vec<Block> {
    let mut out = Vec::new();
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() != Opcode::Iadd {
                continue;
            }
            let args = f.dfg.inst_args(i);
            let has_imm = args.iter().any(|&v| {
                f.dfg.value_def(v).inst().is_some_and(|d| {
                    matches!(
                        f.dfg.insts[d],
                        InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm: c,
                        } if c.bits() == imm
                    )
                })
            });
            if has_imm {
                out.push(b);
            }
        }
    }
    out
}

#[test]
fn hoisted_table_bases_stay_out_of_call_free_loop() {
    let isa = isa();
    let f: Function = cranelift_reader::parse_functions(CALL_FREE_SCAN)
        .unwrap()
        .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    let f = ctx.func;
    for imm in [280, 354] {
        let blocks = find_add_imm_blocks(&f, imm);
        assert!(
            !blocks.is_empty(),
            "missing iadd with imm {imm}:\n{}",
            f.display()
        );
        for b in blocks {
            assert!(
                b == Block::new(0) || b == Block::new(2),
                "iadd with imm {imm} sunk into loop block {b}:\n{}",
                f.display()
            );
        }
    }
}

#[test]
fn calling_loop_does_not_force_keep_addr() {
    let isa = isa();
    let f: Function = cranelift_reader::parse_functions(CALLING_LOOP)
        .unwrap()
        .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    let f = ctx.func;
    // Negative case: compilation must succeed and `block4`'s load must use a
    // sinked `iadd` in `block4` (not force-kept across the call).
    let blocks = find_add_imm_blocks(&f, 280);
    assert!(
        blocks.contains(&Block::new(4)),
        "expected calling loop to sink iadd 280 into block4, got {blocks:?}:\n{}",
        f.display()
    );
}
