//! Regression test for `PLIRON_LOOPVEC_FMA=1`: vectorize unit-stride
//! `acc = fma(a[i], b[i], acc)` dot-product loops with vector loads and an
//! exact ordered scalar `fma` lane reduction (`direct_conv2d` `pconv`/`vconv`).
//!
//! `pliron_cfg` parses env vars once per process, so this lives in its own
//! test binary and checks both `=1` and `=0`.

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{self, WideCaps};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

const DOT_CLIF: &str = "
function %dot(i64, i64) -> f32 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 19
    v3 = iconst.i64 0
    v4 = f32const 0.0
    v5 = iconst.i64 2
    v6 = iconst.i64 1
    jump block1(v3, v4)

block1(v10: i64, v11: f32):
    v12 = ishl v10, v5
    v13 = iadd v0, v12
    v14 = load.f32 notrap v13
    v15 = iadd v1, v12
    v16 = load.f32 notrap v15
    v17 = fma v14, v16, v11
    v18 = iadd v10, v6
    v19 = icmp ult v18, v2
    brif v19, block1(v18, v17), block2(v17)

block2(v20: f32):
    return v20
}";

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

#[test]
fn loopvec_fma_ordered_dot_product() {
    if std::env::var_os("PLIRON_LOOPVEC_FMA").is_none() {
        unsafe { std::env::set_var("PLIRON_LOOPVEC_FMA", "1") };
    }
    let want_on = std::env::var("PLIRON_LOOPVEC_FMA").as_deref() == Ok("1");
    let orig = parse_functions(DOT_CLIF).unwrap().remove(0);
    let mut f = orig.clone();
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let n = loopvec::run(
        &mut f,
        &mut an,
        "dot",
        &na,
        tcfg(),
        true,
        false,
        true,
        &FxHashMap::default(),
        WideCaps::BASE,
    );
    verify(&f);
    let text = format!("{f}");
    if want_on {
        assert!(n > 0, "expected loopvec to vectorize FMA dot:\n{text}");
        assert!(
            text.contains("load.f32x4"),
            "expected vectorized load.f32x4:\n{text}"
        );
        assert!(text.contains("fma"), "expected exact fma:\n{text}");
        // Exact bit-for-bit equality with scalar FMA loop via diffcheck.
        let cfg = Config {
            trials: 16,
            ..Config::default()
        };
        if let Err(m) = check(&orig, &f, &Facts::default(), &cfg) {
            panic!("diffcheck mismatch: {m}\n---- after\n{text}");
        }
    } else {
        assert!(
            !text.contains("load.f32x4"),
            "did not expect load.f32x4 with PLIRON_LOOPVEC_FMA=0:\n{text}"
        );
    }
}
