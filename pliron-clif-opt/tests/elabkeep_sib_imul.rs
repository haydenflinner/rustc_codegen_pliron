//! `PLIRON_ELABKEEP_SIB=imul` (vendored egraph elaborator): integer-only
//! variant of `=mul`. Keeps pure subtrees whose uses span incomparable
//! sibling blocks inside the same loop when they contain >= 2 integer
//! multiplies or an integer div — NOT float `fmul`/`fma`/`fdiv`/`sqrt`
//! (avoiding `image::resize`-style float pressure regressions).
//!
//! `PLIRON_ELABKEEP_SIB` is cached in a `OnceLock`, so this lives in its own
//! test binary separate from `elabkeep_sib.rs` and `elabkeep_sib_mul.rs`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn run_egraph(clif: &str) -> String {
    if std::env::var_os("PLIRON_ELABKEEP_SIB").is_none() {
        unsafe { std::env::set_var("PLIRON_ELABKEEP_SIB", "imul") };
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

const TWO_IMUL_DIAMOND: &str = "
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

const TWO_FMUL_DIAMOND: &str = "
function %f(f32, f32, f32, i64, i64, i64) -> f32 apple_aarch64 {
block0(v0: f32, v1: f32, v2: f32, v3: i64, v4: i64, v5: i64):
    v6 = iconst.i64 0
    jump block1(v6, v0)
block1(v10: i64, v11: f32):
    v12 = fmul v11, v1
    v13 = fmul v12, v2
    v17 = icmp ult v10, v3
    brif v17, block2, block3(v11)
block2:
    v22 = fadd v11, v13
    jump block3(v22)
block3(v30: f32):
    v31 = icmp ult v10, v4
    brif v31, block4, block5(v30)
block4:
    v42 = fsub v30, v13
    jump block5(v42)
block5(v50: f32):
    v51 = iconst.i64 1
    v52 = iadd v10, v51
    v53 = icmp ult v52, v5
    brif v53, block1(v52, v50), block6
block6:
    return v50
}
";

#[test]
fn elabkeep_sib_imul_keeps_imul_and_skips_fmul() {
    let out_imul = run_egraph(TWO_IMUL_DIAMOND);
    let imuls = out_imul.matches(" imul").count();
    assert_eq!(
        imuls, 2,
        "expected 2-imul tree to stay once in block1 under PLIRON_ELABKEEP_SIB=imul:\n{out_imul}"
    );

    let out_fmul = run_egraph(TWO_FMUL_DIAMOND);
    // In `=imul`, the float `fmul` chain is NOT kept in block1, so elaboration
    // sinks/clones it into both sibling blocks (2 * 2 = 4 fmuls).
    let fmuls = out_fmul.matches(" fmul").count();
    assert_eq!(
        fmuls, 4,
        "expected 2-fmul tree NOT to be pinned in block1 under PLIRON_ELABKEEP_SIB=imul:\n{out_fmul}"
    );
}

const SINGLE_IMUL_DAG_DIAMOND: &str = "
function %f(i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):
    v5 = iconst.i64 0
    jump block1(v5, v5)
block1(v10: i64, v11: i64):
    v12 = imul v10, v1
    v13 = iconst.i64 7
    v14 = ushr v12, v13
    v15 = iconst.i64 3
    v16 = band v14, v15
    v17 = iconst.i64 0
    v18 = icmp ne v16, v17
    v19 = iadd v11, v14
    v20 = select v18, v19, v11
    v21 = icmp ult v10, v2
    brif v21, block2, block3(v11)
block2:
    v22 = iadd v20, v3
    jump block3(v22)
block3(v30: i64):
    v31 = icmp ult v10, v3
    brif v31, block4, block5(v30)
block4:
    v42 = iadd v30, v20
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
fn elabkeep_sib_imul_does_not_double_count_dag() {
    let out = run_egraph(SINGLE_IMUL_DAG_DIAMOND);
    let imuls = out.matches(" imul").count();
    assert_eq!(
        imuls, 2,
        "expected single-imul DAG NOT to be pinned in block1 (should clone into both siblings):\n{out}"
    );
}
