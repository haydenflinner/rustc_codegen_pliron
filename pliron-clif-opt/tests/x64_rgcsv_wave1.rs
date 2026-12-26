//! Regression tests for ripgrep/csv x86-64 Wave 1 opt-ins:
//! - `PLIRON_REDUCE_PUSH_ONEUSE`: do not duplicate live `<=64`-bit `iadd`
//!   when pushing `ireduce.i32` through a multi-use `iadd.i64`.
//! - `PLIRON_X64_POPCNT_SSSE3`: lower scalar `popcnt` (`i32`/`i64`) via
//!   SSSE3/AVX `pshufb` + `psadbw` when `!has_popcnt`.

#[cfg(target_arch = "x86_64")]
mod x64 {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile(clif: &str, feats: &[&str]) -> (String, String) {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
        let mut ib = cranelift_codegen::isa::lookup(t).unwrap();
        for f in feats {
            ib.enable(f).unwrap();
        }
        let isa = ib.finish(settings::Flags::new(b)).unwrap();
        let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        let vc = ctx.compiled_code().unwrap().vcode.clone().unwrap();
        let clif_out = ctx.func.display().to_string();
        (clif_out, vc)
    }

    const POPCNT_CLIF: &str = "
function %pc(i32) -> i32 system_v {
block0(v0: i32):
    v1 = popcnt v0
    return v1
}
";

    const POPCNT64_CLIF: &str = "
function %pc64(i64) -> i64 system_v {
block0(v0: i64):
    v1 = popcnt v0
    return v1
}
";

    const REDUCE_PUSH_CLIF: &str = "
function %csv_idx(i64, i8, i64) -> i8 system_v {
block0(v0: i64, v1: i8, v2: i64):
    v3 = uextend.i64 v1
    v4 = iadd v3, v2
    v5 = ireduce.i32 v4
    v6 = iconst.i32 70
    v7 = icmp ult v5, v6
    brif v7, block1, block2
block1:
    v8 = iadd v0, v4
    v9 = load.i8 notrap v8+280
    return v9
block2 cold:
    trap user1
}
";

    #[test]
    fn popcnt_ssse3_honors_knob() {
        if let Ok(v) = std::env::var("RGCSV_CHILD_PC") {
            let (_, vc32) = compile(POPCNT_CLIF, &["has_ssse3", "has_avx", "has_avx2"]);
            let (_, vc64) = compile(POPCNT64_CLIF, &["has_ssse3", "has_avx", "has_avx2"]);
            if v == "1" {
                assert!(vc32.contains("pshufb") && vc32.contains("psadbw"), "expected pshufb+psadbw:\n{vc32}");
                assert!(vc64.contains("pshufb") && vc64.contains("psadbw"), "expected pshufb+psadbw:\n{vc64}");
                assert!(!vc32.contains("0x77777777"), "must not emit 18-insn SWAR:\n{vc32}");
            } else {
                assert!(!vc32.contains("psadbw"), "must stay off when =0:\n{vc32}");
                assert!(!vc64.contains("psadbw"), "must stay off when =0:\n{vc64}");
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::popcnt_ssse3_honors_knob")
                .env("RGCSV_CHILD_PC", val)
                .env("PLIRON_X64_POPCNT_SSSE3", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "popcnt_ssse3 {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn reduce_push_oneuse_honors_knob() {
        if let Ok(v) = std::env::var("RGCSV_CHILD_RP") {
            let (clif, _) = compile(REDUCE_PUSH_CLIF, &[]);
            let iadds = clif.matches(" = iadd").count();
            if v == "iadd" || v == "1" {
                assert!(!clif.contains("uextend.i32"), "must not duplicate iadd.i32:\n{clif}");
                assert_eq!(iadds, 2, "expected only v4 and v8 iadds:\n{clif}");
            } else {
                assert!(clif.contains("uextend.i32") || iadds >= 3, "expected pushed i32 add when =0:\n{clif}");
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("iadd", "iadd")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::reduce_push_oneuse_honors_knob")
                .env("RGCSV_CHILD_RP", val)
                .env("PLIRON_REDUCE_PUSH_ONEUSE", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "reduce_push_oneuse {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
