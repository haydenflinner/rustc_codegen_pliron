//! Wave 1 tokio x86-64 transforms:
//! - `no_fence` on `atomic_store` (emits `mov`, omits `mfence` on x86-TSO;
//!   stores without `no_fence` keep `mfence`)
//! - `PLIRON_X64_BT_SYM=1` (symmetric `(1 << b) & a` -> `btq`)
//! - `PLIRON_MASK01_NICHE=1` (`band p, 1` dominated by `p != 2` when `p` only
//!   receives `band(_, 1)` or sentinel `2`)

use cranelift_codegen::ir::Function;
use pliron_clif_opt::clifpeep;
use pliron_clif_opt::jumpthread::Cd;

const MASK01_NICHE_CLIF: &str = "
function %niche_bool(i8, i8) -> i8 system_v {
block0(v0: i8, v1: i8):
    v2 = iconst.i8 0
    v3 = icmp eq v0, v2
    brif v3, block1, block2

block1:
    v4 = iconst.i8 1
    v5 = band v1, v4
    jump block3(v5)

block2:
    v6 = iconst.i8 2
    jump block3(v6)

block3(v7: i8):
    v8 = iconst.i8 2
    v9 = icmp eq v7, v8
    brif v9, block4, block5

block4:
    return v8

block5:
    v10 = iconst.i8 1
    v11 = band v7, v10
    return v11
}
";

const MASK01_NICHE_UNSOUND_CLIF: &str = "
function %niche_unsound(i8, i8) -> i8 system_v {
block0(v0: i8, v1: i8):
    v2 = iconst.i8 0
    v3 = icmp eq v0, v2
    brif v3, block1, block2

block1:
    v4 = iconst.i8 3
    jump block3(v4)

block2:
    v6 = iconst.i8 2
    jump block3(v6)

block3(v7: i8):
    v8 = iconst.i8 2
    v9 = icmp eq v7, v8
    brif v9, block4, block5

block4:
    return v8

block5:
    v10 = iconst.i8 1
    v11 = band v7, v10
    return v11
}
";

#[test]
fn mask01_niche_folds_excluded_sentinel() {
    let mut f: Function = cranelift_reader::parse_functions(MASK01_NICHE_CLIF)
        .unwrap()
        .remove(0);
    let mut cd = Cd::new();
    let n = clifpeep::mask01_niche(&mut f, &mut cd);
    assert_eq!(n, 1, "expected niche band folded, got:\n{}", f.display());
    assert!(
        !f.display().to_string().contains("band v7"),
        "band v7, 1 should be folded:\n{}",
        f.display()
    );
}

#[test]
fn mask01_niche_rejects_wider_non_sentinel() {
    let mut f: Function = cranelift_reader::parse_functions(MASK01_NICHE_UNSOUND_CLIF)
        .unwrap()
        .remove(0);
    let mut cd = Cd::new();
    let n = clifpeep::mask01_niche(&mut f, &mut cd);
    assert_eq!(n, 0, "must not fold when arg=3 can reach band 1:\n{}", f.display());
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode(clif: &str) -> String {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
        let isa = cranelift_codegen::isa::lookup(t)
            .unwrap()
            .finish(settings::Flags::new(b))
            .unwrap();
        let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        ctx.compiled_code().unwrap().vcode.clone().unwrap()
    }

    const ATOMIC_STORE_SEQ_CLIF: &str = "
function %store_seq(i64, i64) system_v {
block0(v0: i64, v1: i64):
    atomic_store.i64 notrap aligned v1, v0
    return
}
";

    const ATOMIC_STORE_NO_FENCE_CLIF: &str = "
function %store_rel(i64, i64) system_v {
block0(v0: i64, v1: i64):
    atomic_store.i64 notrap aligned no_fence v1, v0
    return
}
";

    const BT_SYM_CLIF: &str = "
function %bt_sym(i64, i64) -> i8 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = ishl v2, v1
    v4 = band v3, v0
    v5 = iconst.i64 0
    v6 = icmp ne v4, v5
    brif v6, block1, block2
block1:
    v7 = iconst.i8 1
    return v7
block2:
    v8 = iconst.i8 0
    return v8
}
";

    #[test]
    fn atomic_store_no_fence_omits_mfence() {
        let seq = compile_vcode(ATOMIC_STORE_SEQ_CLIF);
        let rel = compile_vcode(ATOMIC_STORE_NO_FENCE_CLIF);
        assert!(seq.contains("mfence"), "SeqCst atomic_store must emit mfence:\n{seq}");
        assert!(!rel.contains("mfence"), "no_fence atomic_store must omit mfence:\n{rel}");
    }

    #[test]
    fn bt_sym_honors_knob() {
        if let Ok(v) = std::env::var("WAVE1_CHILD_BT") {
            let vc = compile_vcode(BT_SYM_CLIF);
            if v == "1" {
                assert!(vc.contains("btq"), "expected btq with PLIRON_X64_BT_SYM=1:\n{vc}");
            } else {
                assert!(!vc.contains("btq"), "expected no btq with PLIRON_X64_BT_SYM=0:\n{vc}");
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::bt_sym_honors_knob")
                .env("WAVE1_CHILD_BT", val)
                .env("PLIRON_X64_BT_SYM", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "bt_sym {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

}
