//! `PLIRON_VSELECT_MASK=1` on x86-64: rewrite 128/256/512-bit vector `select`
//! with a scalar integer condition into a broadcast all-0/all-1 mask plus
//! `vpand`/`vpandn`/`vpor` (`band` when one arm is all-zero, `bitselect`
//! otherwise), avoiding lane-by-lane scalarization (`vpinsrw`/`test`/`je`).
//!
//! `PLIRON_VSELECT_MASK` is cached in a `OnceLock`, so this lives in its own
//! test binary.

#![cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::data_value::DataValue;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;

fn enable() {
    if std::env::var_os("PLIRON_VSELECT_MASK").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_MASK", "1") };
    }
}

fn host_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    #[cfg(target_arch = "aarch64")]
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    #[cfg(target_arch = "x86_64")]
    let mut ib = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    #[cfg(target_arch = "aarch64")]
    ib.set("has_fp16", "true").unwrap();
    #[cfg(target_arch = "x86_64")]
    {
        ib.set("has_sse41", "true").unwrap();
        ib.set("has_sse42", "true").unwrap();
        ib.set("has_avx", "true").unwrap();
        ib.set("has_avx2", "true").unwrap();
    }
    ib.finish(settings::Flags::new(fb)).unwrap()
}

#[cfg(target_arch = "x86_64")]
fn x64_isa(avx512: bool) -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    ib.set("has_sse41", "true").unwrap();
    ib.set("has_sse42", "true").unwrap();
    ib.set("has_avx", "true").unwrap();
    ib.set("has_avx2", "true").unwrap();
    if avx512 {
        ib.set("has_avx512f", "true").unwrap();
        ib.set("has_avx512dq", "true").unwrap();
        ib.set("has_avx512vl", "true").unwrap();
    }
    ib.finish(settings::Flags::new(fb)).unwrap()
}

fn run_egraph_clif(clif: &str) -> String {
    enable();
    let isa = host_isa();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compute_cfg();
    ctx.compute_domtree();
    ctx.compute_loop_analysis();
    ctx.egraph_pass(&*isa, &mut ControlPlane::default()).unwrap();
    format!("{}", ctx.func.display())
}

fn eval_egraph_equiv(clif: &str, args: &[DataValue]) {
    enable();
    let orig: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut opt = orig.clone();
    let isa = host_isa();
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
    assert_eq!(run(opt), run(orig), "mismatch for args {args:?}");
}

#[test]
fn select_f32x8_zero_arms_use_mask_band() {
    let clif = "
function %f(i8, f32x8) -> f32x8 system_v {
block0(v0: i8, v1: f32x8):
    v2 = vconst.f32x8 0x0000000000000000000000000000000000000000000000000000000000000000
    v3 = select v0, v1, v2
    return v3
}";
    let out = run_egraph_clif(clif);
    assert!(
        !out.contains("select.f32x8") && out.contains("splat.i32x8") && out.contains("band"),
        "expected splat.i32x8 + band in:\n{out}"
    );
    let clif_l = "
function %f(i8, f32x8) -> f32x8 system_v {
block0(v0: i8, v1: f32x8):
    v2 = vconst.f32x8 0x0000000000000000000000000000000000000000000000000000000000000000
    v3 = select v0, v2, v1
    return v3
}";
    let out_l = run_egraph_clif(clif_l);
    assert!(
        !out_l.contains("select.f32x8")
            && out_l.contains("splat.i32x8")
            && out_l.contains("band"),
        "expected splat.i32x8 + band in:\n{out_l}"
    );
}

#[test]
fn select_f16x8_and_f16x16_use_mask_and_equiv() {
    let clif128 = "
function %f(i8, f16x8, f16x8) -> f16x8 system_v {
block0(v0: i8, v1: f16x8, v2: f16x8):
    v3 = select v0, v1, v2
    return v3
}";
    let out128 = run_egraph_clif(clif128);
    assert!(
        !out128.contains("select.f16x8")
            && out128.contains("splat.i32x4")
            && out128.contains("bitselect"),
        "expected splat.i32x4 + bitselect in:\n{out128}"
    );
    let a = DataValue::V128([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    let b = DataValue::V128([16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1]);
    for c in [0i8, 1, 7, -1] {
        eval_egraph_equiv(clif128, &[DataValue::I8(c), a.clone(), b.clone()]);
    }

    let clif256 = "
function %f(i8, f16x16, f16x16) -> f16x16 system_v {
block0(v0: i8, v1: f16x16, v2: f16x16):
    v3 = select v0, v1, v2
    return v3
}";
    let out256 = run_egraph_clif(clif256);
    assert!(
        !out256.contains("select.f16x16")
            && out256.contains("splat.i32x8")
            && out256.contains("bitselect"),
        "expected splat.i32x8 + bitselect in:\n{out256}"
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn select_i32x8_and_i32x16_compile_x64() {
    enable();
    cranelift_codegen::isa::x64::WIDE_VECTOR_BITS
        .store(256, std::sync::atomic::Ordering::Relaxed);
    let clif256 = "
function %f(i8, i32x8, i32x8) -> i32x8 system_v {
block0(v0: i8, v1: i32x8, v2: i32x8):
    v3 = select v0, v1, v2
    return v3
}";
    let mut isa = x64_isa(false);
    let mut ctx = Context::for_function(cranelift_reader::parse_functions(clif256).unwrap().remove(0));
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let dis = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    assert!(
        dis.contains("vpbroadcastd") && dis.contains("vpand") && dis.contains("vpor"),
        "expected vpbroadcastd+vpand+vpor in:\n{dis}"
    );

    let clif512 = "
function %f(i8, i32x16, i32x16) -> i32x16 system_v {
block0(v0: i8, v1: i32x16, v2: i32x16):
    v3 = select v0, v1, v2
    return v3
}";
    let out512 = {
        enable();
        isa = x64_isa(true);
        let f: Function = cranelift_reader::parse_functions(clif512).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.compute_cfg();
        ctx.compute_domtree();
        ctx.compute_loop_analysis();
        ctx.egraph_pass(&*isa, &mut ControlPlane::default()).unwrap();
        format!("{}", ctx.func.display())
    };
    assert!(
        !out512.contains("select.i32x16")
            && out512.contains("splat.i32x16")
            && out512.contains("bitselect"),
        "expected splat.i32x16 + bitselect in:\n{out512}"
    );
}
