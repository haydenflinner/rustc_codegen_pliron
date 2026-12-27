//! `PLIRON_VSELECT_MASK=1`: rewrite vector `select` with a scalar integer
//! condition into a broadcast mask + `band` (when one arm is all-zero) or
//! `bitselect`, avoiding aarch64 lane-by-lane scalarization (`extractlane +
//! cmp + fcsel + insertlane`).
//!
//! `PLIRON_VSELECT_MASK` is cached in a `OnceLock`, so this lives in its own
//! test binary.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::data_value::DataValue;
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;

fn enable() {
    if std::env::var_os("PLIRON_VSELECT_MASK").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_MASK", "1") };
    }
}

fn compile_disasm(clif: &str) -> String {
    enable();
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    ib.set("has_fp16", "true").unwrap();
    let isa = ib.finish(settings::Flags::new(fb)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .unwrap_or_else(|e| panic!("compile failed: {e:?}"));
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn eval_egraph_equiv(clif: &str, args: &[DataValue]) {
    enable();
    let orig: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut opt = orig.clone();
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    ib.set("has_fp16", "true").unwrap();
    let isa = ib.finish(settings::Flags::new(fb)).unwrap();
    let mut ctx = Context::for_function(opt);
    ctx.compute_cfg();
    ctx.compute_domtree();
    ctx.compute_loop_analysis();
    ctx.egraph_pass(&*isa, &mut ControlPlane::default()).unwrap();
    opt = ctx.func;

    let run = |f: Function| -> Vec<DataValue> {
        let mut store = FunctionStore::default();
        store.add("f".to_string(), &f);
        let state = InterpreterState::default().with_function_store(store);
        match Interpreter::new(state).call_by_name("f", args).unwrap() {
            ControlFlow::Return(vs) => vs.to_vec(),
            other => panic!("unexpected interpreter result: {other:?}"),
        }
    };
    let want = run(orig);
    let got = run(opt);
    assert_eq!(got, want, "mismatch for args {args:?}");
}

#[test]
fn select_f16x8_zero_uses_and_no_fcsel() {
    let clif = "
function %f(i8, f16x8) -> f16x8 apple_aarch64 {
block0(v0: i8, v1: f16x8):
    v2 = vconst.f16x8 0x00000000000000000000000000000000
    v3 = select v0, v1, v2
    return v3
}";
    let dis = compile_disasm(clif);
    assert!(!dis.contains("fcsel"), "unexpected fcsel in:\n{dis}");
    assert!(!dis.contains("mov h"), "unexpected scalar mov h in:\n{dis}");
    assert!(
        (dis.contains("csetm") || dis.contains("csel"))
            && dis.contains("dup ")
            && dis.contains("and v"),
        "expected mask+dup+vector and in:\n{dis}"
    );
    let zero = DataValue::V128([0; 16]);
    let sample = DataValue::V128([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    for c in [0i8, 1, 42, -1] {
        eval_egraph_equiv(clif, &[DataValue::I8(c), sample.clone()]);
    }
    eval_egraph_equiv(clif, &[DataValue::I8(0), zero]);
}

#[test]
fn select_f32x4_zero_left_and_four_siblings_cse() {
    let clif = "
function %f(i64, i64, i64) -> f32x4 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp ult v0, v1
    v4 = vconst.f32x4 0x00000000000000000000000000000000
    v10 = load.f32x4 v2
    v11 = load.f32x4 v2+16
    v12 = load.f32x4 v2+32
    v13 = load.f32x4 v2+48
    v20 = select v3, v10, v4
    v21 = select v3, v11, v4
    v22 = select v3, v12, v4
    v23 = select v3, v13, v4
    v30 = fadd v20, v21
    v31 = fadd v22, v23
    v32 = fadd v30, v31
    return v32
}";
    let dis = compile_disasm(clif);
    assert!(!dis.contains("fcsel"), "unexpected fcsel in:\n{dis}");
    let csetm_n = dis.matches("csetm").count();
    let dup_n = dis.matches("dup ").count();
    let and_n = dis.matches("and v").count();
    assert_eq!(csetm_n, 1, "expected 1 shared csetm in:\n{dis}");
    assert_eq!(dup_n, 1, "expected 1 shared dup in:\n{dis}");
    assert_eq!(and_n, 4, "expected 4 vector and masks in:\n{dis}");
    assert!(
        !dis.contains("cset "),
        "expected bmask(icmp) to emit direct csetm without intermediate cset:\n{dis}"
    );

    // Left-zero form too: select(c, 0, y) -> bic / band(bnot(mask), y).
    let clif_lz = "
function %f(i8, f32x4) -> f32x4 apple_aarch64 {
block0(v0: i8, v1: f32x4):
    v2 = vconst.f32x4 0x00000000000000000000000000000000
    v3 = select v0, v2, v1
    return v3
}";
    let dis_lz = compile_disasm(clif_lz);
    assert!(!dis_lz.contains("fcsel"), "unexpected fcsel in:\n{dis_lz}");
    let sample = DataValue::V128([1, 0, 0, 64, 2, 0, 0, 64, 3, 0, 0, 64, 4, 0, 0, 64]);
    for c in [0i8, 1, -5] {
        eval_egraph_equiv(clif_lz, &[DataValue::I8(c), sample.clone()]);
    }
}

#[test]
fn select_general_uses_bitselect_and_matches_interp() {
    let clif = "
function %f(i32, f32x4, f32x4) -> f32x4 apple_aarch64 {
block0(v0: i32, v1: f32x4, v2: f32x4):
    v3 = select v0, v1, v2
    return v3
}";
    let dis = compile_disasm(clif);
    assert!(!dis.contains("fcsel"), "unexpected fcsel in:\n{dis}");
    assert!(
        dis.contains("bsl ") || dis.contains("bit ") || dis.contains("bif "),
        "expected bsl/bit/bif in:\n{dis}"
    );
    let a = DataValue::V128([0, 0, 0x80, 0x3f, 0, 0, 0, 0x40, 0, 0, 0x40, 0x40, 0, 0, 0x80, 0x40]);
    let b = DataValue::V128([0, 0, 0xa0, 0x40, 0, 0, 0xc0, 0x40, 0, 0, 0xe0, 0x40, 0, 0, 0x00, 0x41]);
    for c in [0i32, 1, 7, -1] {
        eval_egraph_equiv(clif, &[DataValue::I32(c), a.clone(), b.clone()]);
    }

    // 64-bit vector (`f32x2`) stays on AArch64's native single `fcsel d, d, d, cc`.
    let clif64 = "
function %f(i8, f32x2, f32x2) -> f32x2 apple_aarch64 {
block0(v0: i8, v1: f32x2, v2: f32x2):
    v3 = select v0, v1, v2
    return v3
}";
    let dis64 = compile_disasm(clif64);
    assert!(
        dis64.contains("fcsel d") && !dis64.contains("mov s"),
        "expected native fcsel d in f32x2:\n{dis64}"
    );
    let a64 = DataValue::V64([1, 2, 3, 4, 5, 6, 7, 8]);
    let b64 = DataValue::V64([9, 10, 11, 12, 13, 14, 15, 16]);
    for c in [0i8, 1, 9] {
        eval_egraph_equiv(clif64, &[DataValue::I8(c), a64.clone(), b64.clone()]);
    }
}
