//! Regression test for `PLIRON_A64_POPCNT_VEC=1` on aarch64:
//! `popcnt.i64(band(movemask_shrn(v), 0x8888888888888888))` stays in NEON
//! (`shrn` + `and v.8b` + `cnt` + `addv` + `umov`) without bouncing through
//! a GPR (`mov x, v.d[0]; and x; fmov d, x`).

use std::process::Command;

const SRC: &str = r#"
function %movemask_popcnt(i8x16) -> i64 {
block0(v0: i8x16):
    v1 = bitcast.i16x8 little v0
    v2 = iconst.i64 4
    v3 = ushr v1, v2
    v4 = vconst.i16x8 0x00ff00ff00ff00ff00ff00ff00ff00ff
    v5 = band v3, v4
    v6 = unarrow.i16x8 v5, v5
    v7 = bitcast.i64x2 little v6
    v8 = extractlane v7, 0
    v9 = iconst.i64 -8608480567731124088 ; 0x8888888888888888
    v10 = band v8, v9
    v11 = popcnt v10
    return v11
}
"#;

fn compile_disasm(src: &str) -> String {
    use cranelift_codegen::isa;
    use cranelift_codegen::settings::{self, Configurable};
    use target_lexicon::Triple;

    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(fb);
    let triple: Triple = "aarch64-unknown-linux-gnu".parse().unwrap();
    let isa = isa::lookup(triple).unwrap().finish(flags).unwrap();
    let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut ctx = cranelift_codegen::Context::for_function(func);
    ctx.set_disasm(true);
    let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
    code.vcode.clone().unwrap()
}

#[test]
fn popcnt_vec_stays_in_neon() {
    if std::env::var("PLIRON_A64_POPCNT_VEC_INNER").is_ok() {
        let on = std::env::var("PLIRON_A64_POPCNT_VEC").as_deref() == Ok("1");
        let dis = compile_disasm(SRC);
        let has_fmov_to_d = dis.lines().any(|l| l.contains("fmov") && l.contains("d"));
        if on {
            assert!(!has_fmov_to_d, "expected no fmov d, x with PLIRON_A64_POPCNT_VEC=1:\n{dis}");
            assert!(dis.contains("cnt "), "expected cnt instruction:\n{dis}");
            assert!(dis.contains("addv "), "expected addv instruction:\n{dis}");
        } else {
            assert!(has_fmov_to_d, "expected fmov d, x with PLIRON_A64_POPCNT_VEC=0:\n{dis}");
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let st = Command::new(&exe)
            .arg("--exact")
            .arg("popcnt_vec_stays_in_neon")
            .env("PLIRON_A64_POPCNT_VEC_INNER", "1")
            .env("PLIRON_A64_POPCNT_VEC", mode)
            .status()
            .unwrap();
        assert!(st.success(), "PLIRON_A64_POPCNT_VEC={mode} failed");
    }
}
