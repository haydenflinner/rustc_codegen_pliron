//! `PLIRON_ELABKEEP_VCONST`: keep hoisted `vconst` out of call-free loops
//! during egraph elaboration, while stopping at calling loops so 128-bit
//! vector constants are never held live across calls.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};

// A call-free loop where `block3` is on a conditional path inside the loop
// (does not dominate latch `block4`, so `PLIRON_ELABHOT` does not restore the
// loop entry) and exit block `block2` is visited ahead of `block3` in domtree
// preorder (popping Cranelift's `loop_stack`). Both `const0` (splat) and
// `const1` (non-splat) were hoisted to `block0` by the pipeline.
const CALL_FREE_SCAN: &str = "
function %f(i64, i64) -> i64 {
    const0 = 0x20202020202020202020202020202020
    const1 = 0x01020408102040800102040810204080
block0(v0: i64, v1: i64):
    v2 = vconst.i8x16 const0
    v3 = vconst.i8x16 const1
    jump block1(v0)
block1(v4: i64):
    v5 = icmp ult v4, v1
    brif v5, block5, block2
block5:
    v16 = isub v1, v4
    v17 = iconst.i64 16
    v18 = icmp uge v16, v17
    brif v18, block3, block4
block3:
    v6 = load.i8x16 notrap v4
    v7 = icmp eq v6, v2
    v8 = swizzle v3, v6
    v9 = bor v7, v8
    v10 = bitcast.i64x2 little v9
    v11 = extractlane v10, 0
    v15 = iconst.i64 0
    v12 = icmp ne v11, v15
    brif v12, block6, block4
block4:
    v13 = iconst.i64 16
    v14 = iadd v4, v13
    jump block1(v14)
block6:
    return v1
block2:
    return v4
}";

// Same CFG shape, except the loop body calls an external function. Because no
// 128-bit vector register is callee-saved, `PLIRON_ELABKEEP_VCONST` must NOT
// keep `vconst` live across the calling loop.
const CALLING_LOOP: &str = "
function %f(i64, i64) -> i64 {
    sig0 = (i64) -> i64
    fn0 = %helper sig0
    const0 = 0x20202020202020202020202020202020
block0(v0: i64, v1: i64):
    v2 = vconst.i8x16 const0
    jump block1(v0)
block1(v4: i64):
    v5 = icmp ult v4, v1
    brif v5, block5, block2
block5:
    v16 = isub v1, v4
    v17 = iconst.i64 16
    v18 = icmp uge v16, v17
    brif v18, block3, block4
block3:
    v6 = load.i8x16 notrap v4
    v7 = icmp eq v6, v2
    v8 = bitcast.i64x2 little v7
    v9 = extractlane v8, 0
    v10 = call fn0(v9)
    v15 = iconst.i64 0
    v11 = icmp ne v10, v15
    brif v11, block6, block4
block4:
    v12 = iconst.i64 16
    v13 = iadd v4, v12
    jump block1(v13)
block6:
    return v1
block2:
    return v4
}";

fn run_egraph(clif: &str) -> Function {
    if std::env::var_os("PLIRON_ELABKEEP_VCONST").is_none() {
        // SAFETY: passing `PLIRON_ELABKEEP_VCONST=0` overrides this to verify
        // the test fails without the transform.
        unsafe { std::env::set_var("PLIRON_ELABKEEP_VCONST", "1"); }
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compute_cfg();
    ctx.compute_domtree();
    ctx.egraph_pass(&flags, &mut ControlPlane::default()).unwrap();
    cranelift_codegen::verify_function(&ctx.func, &flags).unwrap();
    ctx.func
}

#[test]
fn vconst_stays_hoisted_out_of_call_free_loop() {
    let f = run_egraph(CALL_FREE_SCAN);
    let entry = f.layout.entry_block().unwrap();
    let mut in_entry = 0usize;
    let mut elsewhere = 0usize;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == Opcode::Vconst {
                if b == entry {
                    in_entry += 1;
                } else {
                    elsewhere += 1;
                }
            }
        }
    }
    assert_eq!(in_entry, 2, "expected both vconsts hoisted to entry block:\n{}", f.display());
    assert_eq!(elsewhere, 0, "expected no vconst sunk into loop:\n{}", f.display());
}

#[test]
fn vconst_not_kept_across_calling_loop() {
    let f = run_egraph(CALLING_LOOP);
    let entry = f.layout.entry_block().unwrap();
    let in_entry = f
        .layout
        .block_insts(entry)
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Vconst)
        .count();
    assert_eq!(
        in_entry,
        0,
        "vconst must not be kept live across a calling loop:\n{}",
        f.display()
    );
}
