//! `PLIRON_A64_LOADSINK_USE=1`: sink hoisted non-volatile `notrap` loads down
//! to right before their first same-block use inside load-heavy effect-free
//! epochs, and NEVER sink across an intervening store, call, or trapping op.

use cranelift_codegen::ir::Function;

fn run(clif: &str) -> (usize, String) {
    let mut f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let moved = pliron_clif_opt::clifpeep::a64_sink_loads_to_first_use(&mut f);
    (moved, format!("{}", f.display()))
}

#[test]
fn sinks_hoisted_loads_to_first_use_in_same_epoch() {
    let clif = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = load.i64 notrap v0
    v11 = load.i64 notrap v0+8
    v12 = load.i64 notrap v0+16
    v13 = load.i64 notrap v0+24
    v20 = iadd v1, v1
    v21 = iadd v20, v1
    v22 = iadd v21, v1
    v23 = iadd v22, v1
    v24 = iadd v23, v1
    v25 = iadd v24, v1
    v26 = iadd v25, v1
    v27 = iadd v26, v1
    v30 = iadd v27, v10
    v31 = iadd v30, v11
    v32 = iadd v31, v12
    v33 = iadd v32, v13
    return v33
}
";
    let (moved, out) = run(clif);
    assert_eq!(moved, 4, "expected all 4 loads to sink:\n{out}");
    let p_v27 = out.find("v27 =").unwrap();
    let p_v10 = out.find("v10 =").unwrap();
    let p_v30 = out.find("v30 =").unwrap();
    assert!(
        p_v27 < p_v10 && p_v10 < p_v30,
        "expected v10 sunk between v27 and v30:\n{out}"
    );
}

#[test]
fn does_not_sink_load_across_store() {
    let clif = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = load.i64 notrap v0
    v11 = load.i64 notrap v0+8
    v12 = load.i64 notrap v0+16
    v13 = load.i64 notrap v0+24
    v20 = iadd v1, v1
    v21 = iadd v20, v1
    v22 = iadd v21, v1
    v23 = iadd v22, v1
    store notrap v23, v0
    v24 = iadd v23, v1
    v25 = iadd v24, v1
    v26 = iadd v25, v1
    v30 = iadd v26, v10
    v31 = iadd v30, v11
    v32 = iadd v31, v12
    v33 = iadd v32, v13
    return v33
}
";
    let (moved, out) = run(clif);
    assert_eq!(moved, 0, "must not sink loads across intervening store:\n{out}");
    let p_v10 = out.find("v10 =").unwrap();
    let p_store = out.find("store ").unwrap();
    assert!(p_v10 < p_store, "load crossed store:\n{out}");
}

#[test]
fn does_not_sink_across_intervening_barrier_even_with_later_use() {
    // One load used before the store, three loads used after the store.
    // The three loads used after the store must NOT cross the store.
    let clif = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = load.i64 notrap v0
    v11 = load.i64 notrap v0+8
    v12 = load.i64 notrap v0+16
    v13 = load.i64 notrap v0+24
    v20 = iadd v1, v1
    v21 = iadd v20, v1
    v22 = iadd v21, v1
    v23 = iadd v22, v1
    v24 = iadd v23, v1
    v25 = iadd v24, v1
    v30 = iadd v25, v10
    store notrap v30, v0
    v31 = iadd v30, v11
    v32 = iadd v31, v12
    v33 = iadd v32, v13
    return v33
}
";
    let (moved, out) = run(clif);
    assert_eq!(moved, 1, "only v10 (before store) should sink:\n{out}");
    let p_v10 = out.find("v10 =").unwrap();
    let p_v25 = out.find("v25 =").unwrap();
    let p_v30 = out.find("v30 =").unwrap();
    let p_v11 = out.find("v11 =").unwrap();
    let p_store = out.find("store ").unwrap();
    assert!(p_v25 < p_v10 && p_v10 < p_v30);
    assert!(p_v11 < p_store, "v11 crossed store:\n{out}");
}

#[test]
fn sinks_single_use_splat_of_load_to_first_fma() {
    let clif = "
function %f(i64, f32x4, f32x4, f32x4) -> f32x4 {
block0(v0: i64, v1: f32x4, v2: f32x4, v3: f32x4):
    v10 = load.f32 notrap v0
    v11 = splat.f32x4 v10
    v12 = load.f32 notrap v0+4
    v13 = splat.f32x4 v12
    v14 = load.f32 notrap v0+8
    v15 = splat.f32x4 v14
    v20 = fma v1, v11, v2
    v21 = fma v20, v11, v3
    v22 = fma v21, v11, v2
    v23 = fma v22, v11, v3
    v30 = fma v23, v13, v2
    v31 = fma v30, v13, v3
    v32 = fma v31, v13, v2
    v33 = fma v32, v13, v3
    v40 = fma v33, v15, v2
    return v40
}
";
    let (moved, out) = run(clif);
    assert!(moved >= 2, "expected v12/v13 and v14/v15 pairs to sink:\n{out}");
    let p_v23 = out.find("v23 =").unwrap();
    let p_v12 = out.find("v12 =").unwrap();
    let p_v13 = out.find("v13 =").unwrap();
    let p_v30 = out.find("v30 =").unwrap();
    let p_v33 = out.find("v33 =").unwrap();
    let p_v14 = out.find("v14 =").unwrap();
    let p_v15 = out.find("v15 =").unwrap();
    let p_v40 = out.find("v40 =").unwrap();
    assert!(p_v23 < p_v12 && p_v12 < p_v13 && p_v13 < p_v30, "v12/v13 not sunk:\n{out}");
    assert!(p_v33 < p_v14 && p_v14 < p_v15 && p_v15 < p_v40, "v14/v15 not sunk:\n{out}");
}

#[test]
#[cfg(target_arch = "aarch64")]
fn gemm_24fma_f32_sinking_cuts_spills() {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::settings::{self, Configurable};

    // Build a 24-accumulator (3 rows x 8 B-vectors) f32x4 K-loop with all 3
    // scalar A-loads + splats clustered ahead of the first fmla (the exact
    // `cpu_gemm_kernel_e_f32` shape).
    let mut s = String::from(
        "function %g(i64, i64, i64, i64) -> i64 apple_aarch64 {\n\
block0(v0: i64, v1: i64, v2: i64, v3: i64):\n\
    v99 = f32const 0x0.0\n\
    v100 = splat.f32x4 v99\n\
    v101 = iconst.i64 0\n",
    );
    // 24 accumulator loop params (v200..v223) + induction var v199
    let params: Vec<String> = (0..24).map(|i| format!("v{}: f32x4", 200 + i)).collect();
    let init_args: Vec<String> = (0..24).map(|_| "v100".to_string()).collect();
    s.push_str(&format!("    jump block1(v101, {})\n", init_args.join(", ")));
    s.push_str(&format!("block1(v199: i64, {}):\n", params.join(", ")));
    // 8 B-vectors
    for b in 0..8 {
        s.push_str(&format!("    v{} = load.f32x4 notrap v1+{}\n", 300 + b, b * 16));
    }
    // 3 scalar A-loads + splats clustered up front
    for r in 0..3 {
        s.push_str(&format!("    v{} = load.f32 notrap v0+{}\n", 400 + r, r * 4));
        s.push_str(&format!("    v{} = splat.f32x4 v{}\n", 410 + r, 400 + r));
    }
    // 24 FMAs grouped by row
    for r in 0..3 {
        for b in 0..8 {
            let idx = r * 8 + b;
            s.push_str(&format!(
                "    v{} = fma v{}, v{}, v{}\n",
                500 + idx,
                410 + r,
                300 + b,
                200 + idx
            ));
        }
    }
    let next_args: Vec<String> = (0..24).map(|i| format!("v{}", 500 + i)).collect();
    s.push_str("    v600 = iconst.i64 1\n    v601 = iadd v199, v600\n    v602 = icmp ult v601, v3\n");
    s.push_str(&format!("    brif v602, block1(v601, {}), block2\n", next_args.join(", ")));
    s.push_str("block2:\n");
    for i in 0..24 {
        s.push_str(&format!("    store notrap v{}, v2+{}\n", 500 + i, i * 16));
    }
    s.push_str("    return v199\n}\n");

    let count_q_spills = |sink: bool| -> usize {
        let mut f: Function = cranelift_reader::parse_functions(&s).unwrap().remove(0);
        if sink {
            let moved = pliron_clif_opt::clifpeep::a64_sink_loads_to_first_use(&mut f);
            assert!(moved >= 2, "expected rows 1 & 2 (load, splat) pairs to sink, moved={moved}");
        }
        let mut fb = settings::builder();
        fb.set("opt_level", "none").unwrap();
        let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
            .unwrap()
            .finish(settings::Flags::new(fb))
            .unwrap();
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        let vcode = ctx.compiled_code().unwrap().vcode.clone().unwrap();
        // Count q-register spill/reload ops inside the block1 loop body (between
        // the first `fmla` and `b.lo`/`cmp`).
        let mut in_fmla = false;
        let mut q_spills = 0usize;
        for line in vcode.lines() {
            if line.contains("fmla") {
                in_fmla = true;
            }
            if in_fmla && (line.contains("cmp ") || line.contains("subs ") || line.contains("b.lo")) {
                break;
            }
            if in_fmla
                && (line.contains("ldur q") || line.contains("stur q")
                    || line.contains("ldr q") || line.contains("str q"))
                && line.contains("[sp")
            {
                q_spills += 1;
            }
        }
        q_spills
    };

    let before = count_q_spills(false);
    let after = count_q_spills(true);
    let mut f: Function = cranelift_reader::parse_functions(&s).unwrap().remove(0);
    pliron_clif_opt::clifpeep::a64_sink_loads_to_first_use(&mut f);
    let mut fb = settings::builder();
    fb.set("opt_level", "none").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(fb))
        .unwrap();
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let vcode = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    assert!(
        after < before,
        "expected sinking (load, splat) pairs to reduce in-loop q-spills: before={before}, after={after}\n{vcode}"
    );
}
