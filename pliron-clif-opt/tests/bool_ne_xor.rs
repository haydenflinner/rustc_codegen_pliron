//! `PLIRON_BOOL_NE_XOR=1`: rewrite `icmp.i8 ne a, b` into `bxor.i8 a, b` when
//! both `a` and `b` are provably `{0, 1}` non-constant booleans and the result
//! is materialized as a value (e.g. `found != negate` in `BooleanArray::from_unary`).

use cranelift_codegen::Context;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck;

fn host_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap()
}

const BOOL_NE_CLIF: &str = "function %f(i64, i8) -> i64 system_v {
block0(v0: i64, v1: i8):
    v2 = iconst.i64 1
    v3 = icmp eq v0, v2
    v4 = iconst.i8 1
    v5 = band v1, v4
    v6 = icmp ne v3, v5
    v7 = uextend.i64 v6
    return v7
}";

#[test]
fn rewrites_materialized_bool_ne_to_bxor() {
    let orig: Function = cranelift_reader::parse_functions(BOOL_NE_CLIF)
        .unwrap()
        .remove(0);
    let isa = host_isa();
    let mut ctx = Context::for_function(orig.clone());
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    let opt = ctx.func;
    assert!(
        diffcheck::check(&orig, &opt, &diffcheck::Facts::default(), &diffcheck::Config::default())
            .is_ok(),
        "diffcheck mismatch:\n{}",
        opt.display()
    );
    let txt = format!("{}", opt.display());
    assert!(
        txt.contains("bxor "),
        "expected `bxor` replacing `icmp ne` on {{0,1}} bools:\n{txt}"
    );
    assert!(
        !txt.contains("icmp ne"),
        "expected `icmp ne` to be eliminated:\n{txt}"
    );
}
