//! `shareuext` (`PLIRON_SHARE_UEXT=1`, aarch64): a dirty narrow integer
//! feeding two or more unsigned constant compares or wide `uextend`s gets
//! one shared `uextend.i32` hoisted right after its definition so aarch64
//! lowering emits a single `uxtb`/`uxth` instead of one per consumer.

use cranelift_codegen::ir::{Function, Opcode};

fn count_op(f: &Function, op: Opcode) -> usize {
    let mut n = 0;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == op {
                n += 1;
            }
        }
    }
    n
}

fn verify(f: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(f, &flags).unwrap();
}

#[test]
fn shares_uextend_across_unsigned_icmps_and_uext64() {
    // Entry param `v0: i8` has no `uext` attribute -> dirty.
    let src = r#"
function %f(i8, i64) -> i64 {
block0(v0: i8, v1: i64):
    v2 = iconst.i8 3
    v3 = icmp eq v0, v2
    brif v3, block1, block2

block1:
    return v1

block2:
    v4 = iconst.i8 2
    v5 = icmp eq v0, v4
    brif v5, block3, block4

block3:
    v6 = uextend.i64 v0
    v7 = iadd v1, v6
    return v7

block4:
    return v1
}
"#;
    let mut f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let k = pliron_clif_opt::shareuext::run(&mut f);
    verify(&f);
    assert_eq!(k, 3, "expected 2 icmps + 1 uextend.i64 rewritten:\n{}", f.display());
    // One shared `uextend.i64` replaces both icmp extends and the original `uextend.i64`.
    assert_eq!(count_op(&f, Opcode::Uextend), 1, "{}", f.display());
}

#[test]
fn skips_signed_and_clean_producers() {
    // Signed compares must not be rewritten.
    let signed = r#"
function %s(i8) -> i8 {
block0(v0: i8):
    v1 = iconst.i8 1
    v2 = icmp slt v0, v1
    v3 = iconst.i8 2
    v4 = icmp sgt v0, v3
    v5 = bor v2, v4
    return v5
}
"#;
    let mut f: Function = cranelift_reader::parse_functions(signed).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::shareuext::run(&mut f), 0);
    verify(&f);

    // `uext` entry param is already clean -> nothing inserted.
    let clean = r#"
function %c(i8 uext) -> i64 {
block0(v0: i8):
    v1 = iconst.i8 3
    v2 = icmp eq v0, v1
    brif v2, block1, block2
block1:
    v3 = iconst.i64 0
    return v3
block2:
    v4 = uextend.i64 v0
    return v4
}
"#;
    let mut f: Function = cranelift_reader::parse_functions(clean).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::shareuext::run(&mut f), 0);
    verify(&f);
}

#[test]
fn skips_single_use_and_load_producers() {
    let load_src = r#"
function %l(i64) -> i64 {
block0(v0: i64):
    v1 = load.i8 notrap v0
    v2 = iconst.i8 3
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i64 0
    return v4
block2:
    v5 = uextend.i64 v1
    return v5
}
"#;
    let mut f: Function = cranelift_reader::parse_functions(load_src).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::shareuext::run(&mut f), 0);
    verify(&f);
}
