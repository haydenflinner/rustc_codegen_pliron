//! Regression tests for `PLIRON_PUNROLL_ROT`: late post-`looprot2` unrolling
//! of scalar register-rotation / shift-register loops (`>= 4` header params
//! passed from distinct header params on the backedge, body in `(MAX_BODY, 96]`,
//! including same-stack-slot pointer ranges through single-pred preheaders).

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::punroll;
use rustc_hash::FxHashMap;

fn rot_loop_clif() -> String {
    // 5-element rotating state (4 pure param-to-param rotations + 1 computed) +
    // stack-slot pointer range `[ss0, ss0 + 640)` stepping +16, body ~52 insts
    // (> MAX_BODY=44, <= 96), entering through single-pred preheader `block1`.
    let mut s = String::from(
        "function %rot(i64, i64, i64, i64, i64) -> i64 {
            ss0 = explicit_slot 640, align = 16
        block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):
            v10 = stack_addr.i64 ss0
            v11 = iconst.i64 640
            v12 = iadd v10, v11
            v9 = iconst.i64 7
            jump block1(v10, v0, v1, v2, v3, v4)
        block1(v13: i64, v14: i64, v15: i64, v16: i64, v17: i64, v18: i64):
            v19 = icmp eq v13, v12
            brif v19, block3(v14, v15, v16, v17, v18), block2(v13, v14, v15, v16, v17, v18)
        block2(v20: i64, v21: i64, v22: i64, v23: i64, v24: i64, v25: i64):
            v26 = load.i64 notrap v20
            v27 = load.i64 notrap v20+8
            v28 = iadd v26, v21
",
    );
    // Pad arithmetic chain to ~52 insts (between MAX_BODY=44 and 96).
    let mut cur = 28usize;
    for i in 0..22 {
        let next = cur + 1;
        let next2 = cur + 2;
        s.push_str(&format!(
            "            v{next} = rotr v{cur}, v9\n            v{next2} = bxor v{next}, v{}\n",
            21 + (i % 5)
        ));
        cur = next2;
    }
    s.push_str(&format!(
        "            v200 = iadd v{cur}, v27
            v201 = iconst.i64 16
            v202 = iadd v20, v201
            v203 = icmp ne v202, v12
            brif v203, block2(v202, v22, v23, v24, v25, v200), block3(v22, v23, v24, v25, v200)
        block3(v300: i64, v301: i64, v302: i64, v303: i64, v304: i64):
            v305 = iadd v300, v301
            v306 = iadd v302, v303
            v307 = iadd v305, v306
            v308 = iadd v307, v304
            return v308
        }}"
    ));
    s
}

#[test]
fn punroll_rot_unrolls_same_slot_rotating_loop() {
    if std::env::var_os("PUNROLL_ROT_CHILD").is_some() {
        let mut func: Function = cranelift_reader::parse_functions(&rot_loop_clif())
            .expect("parse CLIF")
            .remove(0);
        let mut an = Analysis::default();
        let prof = FxHashMap::default();
        punroll::set_target_x64(true);
        let want = std::env::var("PLIRON_PUNROLL_ROT").unwrap() == "1";
        let k = punroll::run_rot(&mut func, &mut an, "rot", &prof, false);
        let flags = settings::Flags::new(settings::builder());
        verify_function(&func, &flags).expect("CLIF verify");
        if want {
            assert!(k > 0, "expected PLIRON_PUNROLL_ROT=1 to unroll rotating loop");
        } else {
            assert_eq!(k, 0, "expected PLIRON_PUNROLL_ROT=0 to leave loop rolled");
        }
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let st = std::process::Command::new(&exe)
            .args([
                "--exact",
                "punroll_rot_unrolls_same_slot_rotating_loop",
                "--nocapture",
            ])
            .env("PUNROLL_ROT_CHILD", "1")
            .env("PLIRON_PUNROLL_ROT", val)
            .status()
            .unwrap();
        assert!(st.success(), "child failed for PLIRON_PUNROLL_ROT={val}");
    }
}
