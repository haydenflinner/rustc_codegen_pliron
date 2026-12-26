//! `PLIRON_BUNROLL_REL=1`: bounded unroll of loops whose IV starts at a
//! non-constant base value, steps by constant `s > 0`, and exits on `eq`/`ne`
//! against `base + off` (e.g., scanning an 8-byte chunk with early exit).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::{bunroll, pipeline};

fn run(clif: &str) -> Function {
    let mut func = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut an = pipeline::Analysis::default();
    bunroll::run(&mut func, &mut an);
    func
}

#[test]
fn unrolls_relative_pointer_ne_bound() {
    let val = std::env::var("PLIRON_BUNROLL_REL").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("unrolls_relative_pointer_ne_bound")
                .env("PLIRON_BUNROLL", "1")
                .env("PLIRON_BUNROLL_REL", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_BUNROLL_REL={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let clif = "
function %scan8(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0)

block1(v2: i64):
    v3 = uload8.i64 v2
    v4 = iadd v1, v3
    v5 = uload8.i64 v4
    v6 = iconst.i64 0
    v7 = icmp eq v5, v6
    brif v7, block3(v2), block2

block2:
    v8 = iconst.i64 7
    v9 = iadd v0, v8
    v10 = iconst.i64 1
    v11 = iadd v2, v10
    v12 = icmp ne v2, v9
    brif v12, block1(v11), block4

block3(v13: i64):
    v14 = isub v13, v0
    return v14

block4:
    v15 = iconst.i64 8
    return v15
}
";
    let func = run(clif);
    let txt = func.display().to_string();
    // 8 copies -> 8 uload8 pairs (plus original unreachable tail).
    let loads = txt.matches("uload8").count();
    if on {
        assert!(loads >= 16, "expected 8 unrolled copies (>=16 uload8):\n{txt}");
        // Middle copies folded to unconditional jump, last copy exits to block4.
        let jumps_b4 = txt.matches("jump block4").count();
        assert!(jumps_b4 >= 1, "expected last copy to fold to jump block4:\n{txt}");
        // Original entry should no longer jump to block1.
        assert!(
            !txt.contains("block0(v0: i64, v1: i64):\n    jump block1("),
            "expected block0 to enter unrolled copy 0:\n{txt}"
        );
    } else {
        assert_eq!(loads, 2, "expected no unroll when off:\n{txt}");
    }
}
