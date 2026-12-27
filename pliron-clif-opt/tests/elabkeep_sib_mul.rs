//! `PLIRON_ELABKEEP_SIB=mul` (vendored egraph elaborator): keep pure subtrees
//! whose uses span incomparable sibling blocks inside the same loop when they
//! contain at least two multiplies/fmas or a div/sqrt — NOT cheap add/shift-only
//! chains (avoiding register pressure regressions from pinning cheap values).
//!
//! `PLIRON_ELABKEEP_SIB` is cached in a `OnceLock`, so this lives in its own
//! test binary separate from `elabkeep_sib.rs`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn run_egraph(clif: &str) -> String {
    if std::env::var_os("PLIRON_ELABKEEP_SIB").is_none() {
        unsafe { std::env::set_var("PLIRON_ELABKEEP_SIB", "mul") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compute_cfg();
    ctx.compute_domtree();
    ctx.compute_loop_analysis();
    ctx.egraph_pass(&*isa, &mut ControlPlane::default()).unwrap();
    format!("{}", ctx.func.display())
}

const TWO_MUL_DIAMOND: &str = "
function %f(i64, i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    v6 = iconst.i64 0
    jump block1(v6, v6)
block1(v10: i64, v11: i64):
    v12 = imul v10, v1
    v13 = iconst.i64 32
    v14 = ushr v12, v13
    v15 = iadd v10, v14
    v16 = imul v15, v2
    v17 = icmp ult v10, v3
    brif v17, block2, block3(v11)
block2:
    v20 = iadd v0, v16
    v21 = load.i64 notrap v20
    v22 = iadd v11, v21
    jump block3(v22)
block3(v30: i64):
    v31 = icmp ult v10, v4
    brif v31, block4, block5(v30)
block4:
    v40 = iadd v0, v16
    v41 = load.i64 notrap v40+8
    v42 = iadd v30, v41
    jump block5(v42)
block5(v50: i64):
    v51 = iconst.i64 1
    v52 = iadd v10, v51
    v53 = icmp ult v52, v5
    brif v53, block1(v52, v50), block6
block6:
    return v50
}
";

const DIV_DIAMOND: &str = "
function %f(i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):
    v5 = iconst.i64 0
    jump block1(v5, v5)
block1(v10: i64, v11: i64):
    v12 = udiv v10, v1
    v13 = icmp ult v10, v2
    brif v13, block2, block3(v11)
block2:
    v20 = iadd v0, v12
    v21 = load.i64 notrap v20
    v22 = iadd v11, v21
    jump block3(v22)
block3(v30: i64):
    v31 = icmp ult v10, v3
    brif v31, block4, block5(v30)
block4:
    v40 = iadd v0, v12
    v41 = load.i64 notrap v40+8
    v42 = iadd v30, v41
    jump block5(v42)
block5(v50: i64):
    v51 = iconst.i64 1
    v52 = iadd v10, v51
    v53 = icmp ult v52, v4
    brif v53, block1(v52, v50), block6
block6:
    return v50
}
";

#[test]
fn elabkeep_sib_mul_keeps_multi_mul_and_div() {
    let out_mul = run_egraph(TWO_MUL_DIAMOND);
    let muls = out_mul.matches(" imul").count();
    assert_eq!(
        muls, 2,
        "expected 2-imul tree to stay once in block1 under PLIRON_ELABKEEP_SIB=mul:\n{out_mul}"
    );

    let out_div = run_egraph(DIV_DIAMOND);
    let divs = out_div.matches(" udiv").count();
    assert_eq!(
        divs, 1,
        "expected udiv to stay once in block1 under PLIRON_ELABKEEP_SIB=mul:\n{out_div}"
    );
}
