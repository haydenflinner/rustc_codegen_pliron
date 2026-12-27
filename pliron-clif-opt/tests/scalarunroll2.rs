//! Differential checks for `PLIRON_SCALAR_UNROLL2=1` (`scalarunroll2::run`).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{check, Config, Facts};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

#[test]
fn scalar_unroll2_matches_interpreter() {
    let src = "
function %to_lower(i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = iconst.i32 0
    jump block1(v3)
block1(v10: i64):
    v11 = iadd v0, v10
    v12 = uload8.i32 notrap v11
    v13 = iconst.i32 -65
    v14 = iadd v12, v13
    v15 = iconst.i32 26
    v16 = icmp ult v14, v15
    v17 = iconst.i32 32
    v18 = select v16, v17, v4
    v19 = bor v12, v18
    v20 = iadd v1, v10
    istore8 notrap v19, v20
    v21 = iconst.i64 1
    v22 = iadd v10, v21
    v23 = icmp ne v22, v2
    brif v23, block1(v22), block2
block2:
    return
}";
    let before = parse(src);
    let mut after = before.clone();
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::scalarunroll2::run(&mut after, &mut an);
    assert_eq!(n, 1, "expected 2x unroll:\n{}", after.display());
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&after, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
    check(&before, &after, &Facts::default(), &Config::default())
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
}
