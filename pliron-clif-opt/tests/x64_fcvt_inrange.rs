//! x86-64 `PLIRON_X64_FCVT_INRANGE=1`: when dominating unique-predecessor
//! `brif` guards already prove a float is strictly ordered in
//! `(-1.0, min(max_k + 1, 2^31))` (excluding NaN and +/-inf), lower
//! `fcvt_to_uint_sat.{i8,i16,i32}` and the widened
//! `ireduce.{i8,i16}(umin(umax(fcvt_to_uint_sat.i32 val, 0), max_k))` forms
//! directly to `cvttss2si` / `cvttsd2si` with no `maxss`/`minss` clamp or
//! branchy overflow repair.

#[cfg(target_arch = "x86_64")]
mod x64 {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode(src: &str) -> String {
        let f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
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

    fn run_child(test_name: &str, val: &str) {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg(test_name)
            .env("X64_FCVT_INRANGE_CHILD", val)
            .env("PLIRON_X64_FCVT_INRANGE", val)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{test_name} with PLIRON_X64_FCVT_INRANGE={val} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn guarded_widened(fty: &str, fconst: &str, out_ty: &str, max_k: u64, lo: &str, hi: &str, lo_cc: &str, hi_cc: &str) -> String {
        format!(
            "function %f({fty}) -> {out_ty} system_v {{
block0(v0: {fty}):
    v1 = {fconst} {lo}
    v2 = fcmp {lo_cc} v0, v1
    brif v2, block1, block3
block1:
    v3 = {fconst} {hi}
    v4 = fcmp {hi_cc} v0, v3
    brif v4, block2, block3
block2:
    v5 = fcvt_to_uint_sat.i32 v0
    v6 = iconst.i32 0
    v7 = umax v5, v6
    v8 = iconst.i32 {max_k}
    v9 = umin v7, v8
    v10 = ireduce.{out_ty} v9
    return v10
block3:
    v11 = iconst.{out_ty} 7
    return v11
}}"
        )
    }

    fn guarded_direct(fty: &str, fconst: &str, out_ty: &str, lo: &str, hi: &str, lo_cc: &str, hi_cc: &str) -> String {
        format!(
            "function %f({fty}) -> {out_ty} system_v {{
block0(v0: {fty}):
    v1 = {fconst} {lo}
    v2 = fcmp {lo_cc} v0, v1
    brif v2, block1, block3
block1:
    v3 = {fconst} {hi}
    v4 = fcmp {hi_cc} v0, v3
    brif v4, block2, block3
block2:
    v5 = fcvt_to_uint_sat.{out_ty} v0
    return v5
block3:
    v6 = iconst.{out_ty} 7
    return v6
}}"
        )
    }

    #[test]
    fn fcvt_inrange_positive_and_off_switch() {
        if let Ok(v) = std::env::var("X64_FCVT_INRANGE_CHILD") {
            let on = v == "1";

            // Widened i8 / i16 (horizontal_sample & gaussian_blur shape).
            for (fty, fconst, out_ty, max_k, hi, cvt, clamp) in [
                ("f32", "f32const", "i8", 255, "0x1.000000p8", "cvttss2si", "maxss"),
                ("f32", "f32const", "i16", 65535, "0x1.000000p16", "cvttss2si", "maxss"),
                ("f64", "f64const", "i8", 255, "0x1.000000p8", "cvttsd2si", "maxsd"),
                ("f64", "f64const", "i16", 65535, "0x1.000000p16", "cvttsd2si", "maxsd"),
            ] {
                let src = guarded_widened(fty, fconst, out_ty, max_k, "-0x1.000000p0", hi, "gt", "lt");
                let vc = compile_vcode(&src);
                assert!(vc.contains(cvt), "{fty}->{out_ty} missing {cvt}:\n{vc}");
                if on {
                    assert!(!vc.contains(clamp), "{fty}->{out_ty} kept {clamp} when enabled:\n{vc}");
                } else {
                    assert!(vc.contains(clamp), "{fty}->{out_ty} lost {clamp} when disabled:\n{vc}");
                }
            }

            // Inverted `ule` on the else edge is equivalent to strictly ordered `gt`/`lt`.
            let src_ule = "
function %f(f32) -> i8 system_v {
block0(v0: f32):
    v1 = f32const -0x1.000000p0
    v2 = fcmp ule v0, v1
    brif v2, block3, block1
block1:
    v3 = f32const 0x1.000000p8
    v4 = fcmp uge v0, v3
    brif v4, block3, block2
block2:
    v5 = fcvt_to_uint_sat.i8 v0
    return v5
block3:
    v6 = iconst.i8 0
    return v6
}";
            let vc_ule = compile_vcode(src_ule);
            assert_eq!(!vc_ule.contains("maxss"), on, "ule/uge else-edge:\n{vc_ule}");

            // Direct fcvt_to_uint_sat.{i8,i16,i32} with f32 & f64.
            for (fty, fconst, out_ty, lo, hi, cvt, clamp) in [
                ("f32", "f32const", "i8", "-0x1.000000p0", "0x1.000000p8", "cvttss2si", "maxss"),
                ("f32", "f32const", "i16", "0x0.000000p0", "0x1.000000p16", "cvttss2si", "maxss"),
                ("f32", "f32const", "i32", "0x0.000000p0", "0x1.000000p31", "cvttss2si", "cvt_float32_to_uint32"),
                ("f64", "f64const", "i32", "-0x1.000000p0", "0x1.000000p31", "cvttsd2si", "cvt_float64_to_uint32"),
            ] {
                let lo_cc = if lo.starts_with('-') { "gt" } else { "ge" };
                let src = guarded_direct(fty, fconst, out_ty, lo, hi, lo_cc, "lt");
                let vc = compile_vcode(&src);
                if on {
                    assert!(vc.contains(cvt), "direct {fty}->{out_ty} missing {cvt}:\n{vc}");
                    assert!(!vc.contains(clamp) && !vc.contains("minss") && !vc.contains("minsd"),
                            "direct {fty}->{out_ty} kept clamp/seq when enabled:\n{vc}");
                    assert!(!vc.contains("cvt_float32_to_uint32_sat_seq") && !vc.contains("cvt_float64_to_uint32_sat_seq"),
                            "direct {fty}->{out_ty} emitted sat seq:\n{vc}");
                } else {
                    assert!(vc.contains(clamp), "direct {fty}->{out_ty} missing {clamp} when disabled:\n{vc}");
                }
            }
            // Deep-dominator case: 12 intervening single-pred blocks between
            // the `> -1.0 && < 256.0` guards and `fcvt_to_uint_sat.i32`
            // (matches RGBA `horizontal_sample`, where sibling channels and
            // `put_pixel` bounds checks separate guards from conversion).
            let mut deep = String::from(
                "function %f_deep(f32, i32) -> i32 system_v {
block0(v0: f32, v1: i32):
    v2 = f32const -0x1.000000p0
    v3 = fcmp gt v0, v2
    brif v3, block1, block99
block1:
    v4 = f32const 0x1.000000p8
    v5 = fcmp lt v0, v4
    brif v5, block2, block99
",
            );
            for i in 2..14 {
                deep.push_str(&format!(
                    "block{i}:
    v{c} = iconst.i32 {i}
    v{t} = icmp ne v1, v{c}
    brif v{t}, block{n}, block99
",
                    c = 10 + i * 2,
                    t = 11 + i * 2,
                    n = i + 1
                ));
            }
            deep.push_str(
                "block14:
    v90 = fcvt_to_uint_sat.i32 v0
    return v90
block99:
    v91 = iconst.i32 7
    return v91
}",
            );
            let vc_deep = compile_vcode(&deep);
            if on {
                assert!(vc_deep.contains("cvttss2si"), "deep f32->i32 missing cvttss2si:\n{vc_deep}");
                assert!(
                    !vc_deep.contains("cvt_float32_to_uint32_sat_seq"),
                    "deep f32->i32 missed FCVT_INRANGE (>8 idoms):\n{vc_deep}"
                );
            } else {
                assert!(
                    vc_deep.contains("cvt_float32_to_uint32_sat_seq"),
                    "deep f32->i32 should keep sat seq when disabled:\n{vc_deep}"
                );
            }
            return;
        }
        run_child("x64::fcvt_inrange_positive_and_off_switch", "0");
        run_child("x64::fcvt_inrange_positive_and_off_switch", "1");
    }

    #[test]
    fn fcvt_inrange_soundness_negatives() {
        if std::env::var("X64_FCVT_INRANGE_CHILD").is_ok() {
            let cases: &[(&str, String)] = &[
                // Unordered `ugt` / `ult` admit NaN!
                ("ugt_lo", guarded_direct("f32", "f32const", "i8", "-0x1.000000p0", "0x1.000000p8", "ugt", "lt")),
                ("ult_hi", guarded_direct("f32", "f32const", "i8", "-0x1.000000p0", "0x1.000000p8", "gt", "ult")),
                // Inclusive `-1.0` allows `-1.0`, whose cvtt is `-1`, not `0`.
                ("ge_neg1", guarded_direct("f32", "f32const", "i8", "-0x1.000000p0", "0x1.000000p8", "ge", "lt")),
                // Inclusive `256.0` allows `256.0`, whose cvtt truncates to `0` mod 256.
                ("le_256", guarded_direct("f32", "f32const", "i8", "-0x1.000000p0", "0x1.000000p8", "gt", "le")),
                // `le 2147483648.0` allows 2^31 (signed i32 overflow).
                ("le_2p31", guarded_direct("f64", "f64const", "i32", "0x0.000000p0", "0x1.000000p31", "ge", "le")),
                // Missing lower bound.
                (
                    "no_lo",
                    "function %f(f32) -> i8 system_v {
block0(v0: f32):
    v1 = f32const 0x1.000000p8
    v2 = fcmp lt v0, v1
    brif v2, block1, block2
block1:
    v3 = fcvt_to_uint_sat.i8 v0
    return v3
block2:
    v4 = iconst.i8 0
    return v4
}".to_string(),
                ),
                // `!(v0 <= -1.0)` on else edge admits NaN (`UnorderedOrGreaterThan`).
                (
                    "ordered_le_else",
                    "function %f(f32) -> i8 system_v {
block0(v0: f32):
    v1 = f32const -0x1.000000p0
    v2 = fcmp le v0, v1
    brif v2, block3, block1
block1:
    v3 = f32const 0x1.000000p8
    v4 = fcmp lt v0, v3
    brif v4, block2, block3
block2:
    v5 = fcvt_to_uint_sat.i8 v0
    return v5
block3:
    v6 = iconst.i8 0
    return v6
}".to_string(),
                ),
                // Multi-predecessor join before conversion.
                (
                    "multi_pred",
                    "function %f(f32, i32) -> i8 system_v {
block0(v0: f32, v99: i32):
    brif v99, block1, block4
block1:
    v1 = f32const -0x1.000000p0
    v2 = fcmp gt v0, v1
    brif v2, block2, block5
block2:
    v3 = f32const 0x1.000000p8
    v4 = fcmp lt v0, v3
    brif v4, block3, block5
block3:
    v5 = fcvt_to_uint_sat.i8 v0
    return v5
block4:
    jump block3
block5:
    v6 = iconst.i8 0
    return v6
}".to_string(),
                ),
            ];
            for (name, src) in cases {
                let vc = compile_vcode(src);
                if name.contains("2p31") {
                    assert!(
                        vc.contains("cvt_float64_to_uint32_sat_seq"),
                        "negative case {name} should NOT fire:\n{vc}"
                    );
                } else {
                    assert!(
                        vc.contains("maxss") && vc.contains("minss"),
                        "negative case {name} should keep maxss/minss:\n{vc}"
                    );
                }
            }
            return;
        }
        run_child("x64::fcvt_inrange_soundness_negatives", "1");
    }
}
