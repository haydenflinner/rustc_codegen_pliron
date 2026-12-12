//! Rotating a top-tested counted loop must not cascade down the loop body.
//! Before the guard the rotated loop's first body block became the new loop
//! header and was itself rotated, repeating until the whole first iteration
//! existed twice: once ahead of the rotated residual loop and once in it.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashMap;

const DIGIT_LOOP: &str = r#"
function u0:0(i64, i64) -> i32 fast {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i32 0
    jump block1(v2, v3)

block1(v10: i64, v11: i32):
    v12 = icmp ult v10, v1
    brif v12, block3, block4

block3:
    v13 = iadd v0, v10
    v14 = uload8.i32 notrap v13
    v15 = iconst.i32 48
    v16 = isub v14, v15
    v17 = iconst.i32 9
    v18 = icmp ugt v16, v17
    brif v18, block5, block6

block6:
    v19 = iconst.i32 10
    v20 = imul v11, v19
    v21 = iadd v20, v16
    v22 = iconst.i64 1
    v23 = iadd v10, v22
    jump block1(v23, v21)

block4:
    return v11

block5:
    v30 = iconst.i32 0
    return v30
}
"#;

fn count(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

fn flags() -> settings::Flags {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    settings::Flags::new(b)
}

#[test]
fn rotation_does_not_cascade_into_first_iteration_copy() {
    // Opt-in at this commit; the default flip is separate.
    unsafe { std::env::set_var("PLIRON_LOOPROT_ONCE", "1") };
    // This test pins the default-on behavior; PLIRON_LOOPROT_ONCE=0 is the
    // kill switch.
    let mut f = cranelift_reader::parse_functions(DIGIT_LOOP)
        .unwrap()
        .remove(0);
    let mut an = Analysis::default();
    let mut derived = pliron_clif_opt::vmap::VMap::default();
    let n = pliron_clif_opt::looprot::run_with(
        &mut f,
        &mut an,
        &mut derived,
        false,
        &FxHashMap::default(),
    );
    assert_eq!(n, 1, "only the counted header may rotate:\n{}", f.display());
    // The pipeline runs a late second rotation round. Reusing its Analysis
    // must not restart the cascade there either.
    let n2 = pliron_clif_opt::looprot::run_with(
        &mut f,
        &mut an,
        &mut derived,
        false,
        &FxHashMap::default(),
    );
    assert_eq!(n2, 0, "second round restarted the cascade:\n{}", f.display());
    verify_function(&f, &flags()).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert_eq!(
        count(&f, Opcode::Imul),
        1,
        "the digit body was copied into a first iteration:\n{}",
        f.display()
    );
    assert_eq!(
        count(&f, Opcode::Uload8),
        1,
        "the digit load was copied into a first iteration:\n{}",
        f.display()
    );
}
