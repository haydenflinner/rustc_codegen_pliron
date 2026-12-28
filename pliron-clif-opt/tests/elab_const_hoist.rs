//! `PLIRON_ELAB_CONST_HOIST=1` (vendored egraph elaborator): do not let a
//! 0-operand scalar constant (`iconst`/`f32const`/`f64const`) placed inside a
//! loop trap an otherwise loop-invariant pure instruction inside that loop
//! during `keep_out_of_loop`.
//!
//! Matches `compute_direct` x86-64: the incoming function computed
//! `ishl(outer, 3) -> fcvt_from_uint -> fadd(_, f32const)` in the outer loop
//! preheader (`block0`), used only inside the inner loop body (`block2`).
//! When `PLIRON_ELABPOP=1` pops the inner loop on its exit block (`block3`,
//! ordered before `block2` in domtree preorder), the elaborator placed the
//! `iconst 3` / `f32const 1.0` operands inside `block2`, blocking
//! `keep_out_of_loop` (`args_in == true`) and sinking the whole chain into
//! the inner loop.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn run_egraph(clif: &str) -> String {
    if std::env::var_os("PLIRON_ELAB_CONST_HOIST").is_none() {
        unsafe { std::env::set_var("PLIRON_ELAB_CONST_HOIST", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    #[cfg(target_arch = "aarch64")]
    let target = "aarch64-apple-darwin";
    #[cfg(target_arch = "x86_64")]
    let target = "x86_64-unknown-linux-gnu";
    let isa = cranelift_codegen::isa::lookup_by_name(target)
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

const PREHEADER_CHAIN_SUNK_BY_CONST: &str = "
function %f(i64, i64, f32) -> f32 {
block0(v0: i64, v1: i64, v2: f32):
    v3 = iconst.i64 3
    v4 = ishl v0, v3
    v5 = fcvt_from_uint.f32 v4
    v6 = f32const 0x1.000000p0
    v7 = fadd v5, v6
    v8 = iconst.i64 0
    jump block1(v8, v2)
block1(v10: i64, v11: f32):
    v12 = icmp ult v10, v1
    brif v12, block2, block3(v11)
block3(v20: f32):
    return v20
block2:
    v13 = fma v11, v7, v7
    v14 = iconst.i64 1
    v15 = iadd v10, v14
    jump block1(v15, v13)
}
";

fn block_body<'a>(clif: &'a str, name: &str) -> &'a str {
    let start = clif
        .find(&format!("{name}:"))
        .or_else(|| clif.find(&format!("{name}(")))
        .unwrap_or_else(|| panic!("missing {name} in:\n{clif}"));
    let rest = &clif[start..];
    let end = rest.find("\n\n").unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn elab_const_hoist_keeps_ishl_fcvt_fadd_out_of_loop() {
    let out = run_egraph(PREHEADER_CHAIN_SUNK_BY_CONST);
    let body = block_body(&out, "block2");
    assert!(
        !body.contains("ishl") && !body.contains("fcvt_from_uint") && !body.contains("fadd"),
        "expected loop-invariant chain to stay hoisted out of block2:\n{out}"
    );
    let pre = block_body(&out, "block0");
    assert!(
        pre.contains("ishl") && pre.contains("fcvt_from_uint") && pre.contains("fadd"),
        "expected loop-invariant chain in block0:\n{out}"
    );
}
