//! Regression test for `PLIRON_MINTRIP_STEP=1`: hoist multi-exit countdown
//! guards stepping by constant `d = -32` (such as `png::filter_internal`'s
//! `chunks_exact(32)` zip loops) into a single counted pre-loop.
//!
//! `pliron_cfg` parses env vars once per process, so this lives in its own
//! test binary and checks both `=1` and `=0`.

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::mintrip;
use pliron_clif_opt::pipeline::Analysis;

const STEP32_CLIF: &str = "
function %chunks32(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = iconst.i64 32
    v5 = iconst.i64 -32
    jump block1(v0, v3)

block1(v10: i64, v11: i64):
    v12 = iadd v10, v1
    v13 = icmp ult v12, v4
    brif v13, block4(v11), block2

block2:
    v14 = iadd v10, v2
    v15 = icmp ult v14, v4
    brif v15, block4(v11), block3

block3:
    v16 = iadd v11, v4
    v17 = iadd v10, v5
    v18 = icmp ult v17, v4
    brif v18, block4(v16), block1(v17, v16)

block4(v20: i64):
    return v20
}";

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

#[test]
fn mintrip_step32_hoists_countdown_guards() {
    if std::env::var_os("PLIRON_MINTRIP_STEP").is_none() {
        unsafe { std::env::set_var("PLIRON_MINTRIP_STEP", "1") };
    }
    let want_on = std::env::var("PLIRON_MINTRIP_STEP").as_deref() == Ok("1");
    let orig = parse_functions(STEP32_CLIF).unwrap().remove(0);
    let mut f = orig.clone();
    let mut an = Analysis::default();
    let n = mintrip::run(&mut f, &mut an);
    verify(&f);
    if want_on {
        assert_eq!(n, 1, "expected mintrip_step to rewrite countdown loop:\n{f}");
        let cfg = Config {
            trials: 32,
            ..Config::default()
        };
        if let Err(m) = check(&orig, &f, &Facts::default(), &cfg) {
            panic!("diffcheck mismatch: {m}\n---- after\n{f}");
        }
    } else {
        assert_eq!(n, 0, "expected no rewrite with PLIRON_MINTRIP_STEP=0:\n{f}");
    }
}
