//! Regression test for `PLIRON_LOOPVEC_FMA=1`: vectorize unit-stride
//! `acc = fma(a[i], b[i], acc)` dot-product loops with vector loads and an
//! exact ordered scalar `fma` lane reduction (`direct_conv2d` `pconv`/`vconv`).
//!
//! `pliron_cfg` parses env vars once per process, so this lives in its own
//! test binary and checks both `=1` and `=0`.

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings;
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;
use cranelift_reader::parse_functions;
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
function %dot(i64, i64, i64) -> f32 system_v {
block0(v0: i64, v1: i64, v2: i64):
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

fn eval_dot(f: &Function, a: &[f32], b: &[f32]) -> f32 {
    use cranelift_codegen::data_value::DataValue;
    let mut store = FunctionStore::default();
    let name = f.name.to_string();
    store.add(name.clone(), f);
    let state = InterpreterState::default().with_function_store(store);
    let mut interp = Interpreter::new(state);
    let args = [
        DataValue::I64(a.as_ptr() as i64),
        DataValue::I64(b.as_ptr() as i64),
        DataValue::I64(a.len() as i64),
    ];
    match interp.call_by_name(&name, &args).unwrap() {
        ControlFlow::Return(vs) => match vs[0] {
            DataValue::F32(x) => f32::from_bits(x.bits()),
            ref other => panic!("unexpected return {other:?}"),
        },
        other => panic!("unexpected control flow {other:?}"),
    }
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
        // Exact bit-for-bit equality with scalar FMA loop.
        let a: Vec<f32> = (0..19).map(|i| (i as f32) * 0.125 - 1.0).collect();
        let b: Vec<f32> = (0..19).map(|i| (i as f32) * 0.375 + 0.25).collect();
        let got = eval_dot(&f, &a, &b);
        let exp = a
            .iter()
            .zip(&b)
            .fold(0.0f32, |acc, (&x, &y)| x.mul_add(y, acc));
        assert_eq!(got.to_bits(), exp.to_bits(), "got={got} exp={exp}");
    } else {
        assert!(
            !text.contains("load.f32x4"),
            "did not expect load.f32x4 with PLIRON_LOOPVEC_FMA=0:\n{text}"
        );
    }
}
