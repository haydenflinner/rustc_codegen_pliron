//! x86-64 image float-conversion transforms:
//! - `PLIRON_X64_FCVT_UWIDEN=1`: `(fcvt_from_uint $F32X4 (uwiden_{low,high} $I32X4 _))`
//!   lowers to a single `cvtdq2ps` instead of the 9-instruction SSE2 split.
//! - `PLIRON_SATCLAMP_X64_NARROW=1`: on x86-64, `satclamp` keeps `umax 0` and
//!   `umin 255|65535` on `fcvt_to_uint_sat.i32` feeding `ireduce.{i8,i16}` so
//!   `lower.isle` rules 4/5 emit `maxss; minss; cvttss2si` (4 insns) instead
//!   of the 9-instruction branchy `0x4f000000` scalar `f32 -> u32` sequence.

use cranelift_codegen::ir::Function;
use pliron_cfg::target::Target;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn numcast(ty: &str, max_k: u64, bound: &str) -> String {
    format!(
        "function %f(f32) -> {ty} system_v {{
block0(v0: f32):
    v1 = f32const -0x1.000000p0
    v2 = fcmp gt v0, v1
    brif v2, block1, block3
block1:
    v3 = f32const {bound}
    v4 = fcmp lt v0, v3
    brif v4, block2, block3
block2:
    v5 = fcvt_to_uint_sat.i32 v0
    v6 = iconst.i32 0
    v7 = umax v5, v6
    v8 = iconst.i32 {max_k}
    v9 = umin v7, v8
    v10 = ireduce.{ty} v9
    return v10
block3:
    v11 = iconst.{ty} 7
    return v11
}}"
    )
}

fn run_satclamp(src: &str, target: &Target) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let mut an = Analysis::default();
    let (cfg, dt) = an.cfg_dt(&after);
    let k = pliron_clif_opt::satclamp::run_with(&mut after, cfg, dt, target);
    (before, after, k)
}

#[test]
fn satclamp_x64_narrow_preserves_clamp_only_on_x64() {
    if let Ok(v) = std::env::var("X64_NARROW_CHILD") {
        for (ty, max_k, bound) in [("i8", 255, "0x1.000000p8"), ("i16", 65535, "0x1.000000p16")] {
            let src = numcast(ty, max_k, bound);
            let (before, after_x64, k_x64) = run_satclamp(&src, &Target::x86_64());
            let (_b2, after_a64, k_a64) = run_satclamp(&src, &Target::aarch64());
            // AArch64 always strips both clamps.
            assert_eq!(k_a64, 2, "aarch64 should strip both clamps:\n{}", after_a64.display());
            let s_x64 = after_x64.display().to_string();
            if v == "1" {
                assert_eq!(k_x64, 0, "x64 should preserve narrow clamp when enabled:\n{s_x64}");
                assert!(s_x64.contains("umax") && s_x64.contains("umin"), "{s_x64}");
            } else {
                assert_eq!(k_x64, 2, "x64 should strip when disabled:\n{s_x64}");
                assert!(!s_x64.contains("umax") && !s_x64.contains("umin"), "{s_x64}");
            }
            let cfg = Config { trials: 512, ..Config::default() };
            if let Err(m) = check(&before, &after_x64, &Facts::default(), &cfg) {
                panic!("{m}\n{s_x64}");
            }
        }
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for (val, label) in [("0", "off"), ("1", "on")] {
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("satclamp_x64_narrow_preserves_clamp_only_on_x64")
            .env("X64_NARROW_CHILD", val)
            .env("PLIRON_SATCLAMP_X64_NARROW", val)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "satclamp_x64_narrow {label} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use super::*;
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode(f: Function) -> String {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
        let isa = cranelift_codegen::isa::lookup(t)
            .unwrap()
            .finish(settings::Flags::new(b))
            .unwrap();
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        ctx.compiled_code().unwrap().vcode.clone().unwrap()
    }

    const FCVT_UWIDEN_LOW_CLIF: &str = "
function %f_lo(i8x16) -> f32x4 system_v {
block0(v0: i8x16):
    v1 = uwiden_low v0
    v2 = uwiden_low v1
    v3 = fcvt_from_uint.f32x4 v2
    return v3
}
";

    const FCVT_UWIDEN_HIGH_CLIF: &str = "
function %f_hi(i16x8) -> f32x4 system_v {
block0(v0: i16x8):
    v1 = uwiden_high v0
    v2 = fcvt_from_uint.f32x4 v1
    return v2
}
";

    #[test]
    fn fcvt_uwiden_emits_cvtdq2ps() {
        if let Ok(v) = std::env::var("FCVT_UWIDEN_CHILD") {
            for (label, src) in [("lo", FCVT_UWIDEN_LOW_CLIF), ("hi", FCVT_UWIDEN_HIGH_CLIF)] {
                let f = cranelift_reader::parse_functions(src).unwrap().remove(0);
                let vc = compile_vcode(f);
                if v == "1" {
                    assert!(vc.contains("cvtdq2ps"), "{label} expected cvtdq2ps with =1:\n{vc}");
                    assert!(!vc.contains("pslld"), "{label} must not emit SSE2 split with =1:\n{vc}");
                } else {
                    assert!(vc.contains("pslld"), "{label} expected SSE2 split with =0:\n{vc}");
                }
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::fcvt_uwiden_emits_cvtdq2ps")
                .env("FCVT_UWIDEN_CHILD", val)
                .env("PLIRON_X64_FCVT_UWIDEN", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "fcvt_uwiden {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn satclamp_x64_narrow_lowers_to_maxss_minss() {
        if let Ok(v) = std::env::var("X64_NARROW_VC_CHILD") {
            let (_b, after, _k) = run_satclamp(&numcast("i16", 65535, "0x1.000000p16"), &Target::x86_64());
            let vc = compile_vcode(after);
            if v == "1" {
                assert!(
                    vc.contains("maxss") && vc.contains("minss") && vc.contains("cvttss2si"),
                    "expected branchless narrow cvt with =1:\n{vc}"
                );
                assert!(!vc.contains("cvt_float32_to_uint32_sat_seq"), "must not emit branchy seq with =1:\n{vc}");
            } else {
                assert!(
                    vc.contains("cvt_float32_to_uint32_sat_seq"),
                    "expected branchy seq with =0:\n{vc}"
                );
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::satclamp_x64_narrow_lowers_to_maxss_minss")
                .env("X64_NARROW_VC_CHILD", val)
                .env("PLIRON_SATCLAMP_X64_NARROW", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "satclamp_x64_narrow vcode {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
