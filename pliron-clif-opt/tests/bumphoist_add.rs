//! `PLIRON_BUMPHOIST_ADD`: when `bump_hoist` rewrites post-bump uses of the
//! pre-bump pointer `p` in terms of `q = p + k`, constant-offset `iadd(p, c)`
//! / `isub(p, c)` uses fold directly onto `q` (`q + (c - k)`) instead of
//! emitting `sub p_loc, q, #k; add r, p_loc, #c`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const LOOP: &str = "
function %f(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0)
block1(v3: i64):
    v4 = icmp ult v3, v1
    brif v4, block2, block4
block2:
    v5 = uload8.i32 notrap v3
    v6 = iconst.i64 1
    v7 = iadd v3, v6
    store.i64 notrap v7, v2
    v8 = iconst.i64 2
    v9 = iadd v3, v8
    v10 = iconst.i32 32
    v11 = icmp eq v5, v10
    brif v11, block1(v7), block3(v9)
block3(v12: i64):
    return v12
block4:
    return v3
}";

fn compile_asm(clif: &str) -> String {
    if std::env::var_os("PLIRON_BUMPHOIST_ADD").is_none() {
        // SAFETY: passing `PLIRON_BUMPHOIST_ADD=0` overrides this to verify
        // the test fails without the transform.
        unsafe { std::env::set_var("PLIRON_BUMPHOIST_ADD", "1"); }
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn postinc_add_folds_without_remat_sub() {
    let vcode = compile_asm(LOOP);
    let subs: Vec<&str> = vcode
        .lines()
        .filter(|l| l.trim_start().starts_with("sub "))
        .collect();
    assert!(
        subs.is_empty(),
        "expected no remat `sub` when `p + 2` folds onto `q = p + 1`:\n{vcode}"
    );
    assert!(
        vcode.lines().any(|l| l.contains("add ") && l.contains("#1")),
        "expected folded `add ..., #1` in vcode:\n{vcode}"
    );
}
