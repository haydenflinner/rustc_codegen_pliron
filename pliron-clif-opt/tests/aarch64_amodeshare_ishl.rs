//! Regression test for `PLIRON_AMODESHARE_ISHL=1` on aarch64:
//! a multi-use `iadd(base, ishl(i, 4))` accessed at offsets 0, 4, and 8
//! (struct stride 16) must not emit a standalone `lsl` alongside
//! `add x, base, i, lsl #4`.

use std::process::Command;

const SRC: &str = r#"
function %struct16_read(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = iconst.i64 4
    v11 = ishl v1, v10
    v12 = iadd v0, v11
    v20 = uload8.i64 v12+0
    v21 = uload32.i64 v12+4
    v22 = load.i64 v12+8
    v23 = uload8.i64 v12+12
    v30 = iadd v20, v21
    v31 = iadd v30, v22
    v32 = iadd v31, v23
    return v32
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
fn amodeshare_ishl_avoids_duplicate_lsl() {
    if std::env::var("PLIRON_AMODESHARE_ISHL_INNER").is_ok() {
        let on = std::env::var("PLIRON_AMODESHARE_ISHL").as_deref() == Ok("1");
        let dis = compile_disasm(SRC);
        let lsl_count = dis
            .lines()
            .filter(|l| l.contains("lsl ") && !l.contains("add "))
            .count();
        if on {
            assert_eq!(lsl_count, 0, "expected no standalone lsl with PLIRON_AMODESHARE_ISHL=1:\n{dis}");
            assert!(
                (dis.contains("ldrb") || dis.contains("ldurb")) && dis.contains("[x"),
                "missing ldrb/ldurb:\n{dis}"
            );
        } else {
            assert!(lsl_count >= 1, "expected standalone lsl with PLIRON_AMODESHARE_ISHL=0:\n{dis}");
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let st = Command::new(&exe)
            .arg("--exact")
            .arg("amodeshare_ishl_avoids_duplicate_lsl")
            .env("PLIRON_AMODESHARE_ISHL_INNER", "1")
            .env("PLIRON_AMODESHARE_ISHL", mode)
            .status()
            .unwrap();
        assert!(st.success(), "PLIRON_AMODESHARE_ISHL={mode} failed");
    }
}
