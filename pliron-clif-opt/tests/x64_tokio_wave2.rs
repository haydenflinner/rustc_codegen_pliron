//! Wave 2 tokio x86-64 transforms:
//! - `PLIRON_STOREMERGE=1`: coalesce adjacent constant narrow integer stores
//!   into wider little-endian stores (`2x i8 -> i16`, out-of-order zero runs,
//!   etc.), respecting intervening loads and volatile accesses.
//! - `PLIRON_X64_TLS_FS=1`: lower ELF initial-exec `tls_value` whose
//!   surviving uses are constant-offset loads/stores as `elf_tls_ie_off` +
//!   `%fs:[base + off]` memory ops (cloning non-foldable cold-path uses into
//!   ordinary `elf_tls_ie`).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::target::Target;
use pliron_clif_opt::storemerge;

const ADJ_BYTES_CLIF: &str = "
function %adj_bytes(i64) system_v {
block0(v0: i64):
    v1 = iconst.i32 1
    istore8 notrap aligned v1, v0+60
    v2 = iconst.i32 -128
    istore8 notrap aligned v2, v0+61
    return
}
";

const OOO_ZERO_CLIF: &str = "
function %ooo_zero(i64) system_v {
block0(v0: i64):
    v1 = iconst.i32 0
    istore8 notrap v1, v0+1
    istore8 notrap v1, v0+2
    istore8 notrap v1, v0
    return
}
";

const INTERVENING_LOAD_CLIF: &str = "
function %intervening_load(i64) -> i8 system_v {
block0(v0: i64):
    v1 = iconst.i32 1
    istore8 notrap v1, v0
    v2 = load.i8 notrap v0+1
    v3 = iconst.i32 2
    istore8 notrap v3, v0+1
    return v2
}
";

const VOLATILE_CLIF: &str = "
function %vol_bytes(i64) system_v {
block0(v0: i64):
    v1 = iconst.i32 1
    istore8 volatile v1, v0
    v2 = iconst.i32 2
    istore8 volatile v2, v0+1
    return
}
";

#[test]
fn storemerge_coalesces_adjacent_const_bytes() {
    let mut f: Function = cranelift_reader::parse_functions(ADJ_BYTES_CLIF)
        .unwrap()
        .remove(0);
    let n = storemerge::run(&mut f, Target::x86_64());
    assert!(n >= 2, "expected merged pair:\n{}", f.display());
    let s = f.display().to_string();
    assert!(s.contains("-32767") || s.contains("0x8001") || s.contains("32769"), "expected 0x8001:\n{s}");
    assert!(!s.contains("istore8"), "old istore8 should be removed:\n{s}");
    assert!(!s.contains("aligned"), "widened store must clear aligned:\n{s}");
}

#[test]
fn storemerge_coalesces_out_of_order_zero_run() {
    let mut f: Function = cranelift_reader::parse_functions(OOO_ZERO_CLIF)
        .unwrap()
        .remove(0);
    let n = storemerge::run(&mut f, Target::x86_64());
    assert_eq!(n, 3, "expected 3 -> 2 store merge:\n{}", f.display());
    let s = f.display().to_string();
    assert_eq!(s.matches("store notrap").count(), 2, "{s}");
}

#[test]
fn storemerge_respects_intervening_load_and_volatile() {
    let mut f1: Function = cranelift_reader::parse_functions(INTERVENING_LOAD_CLIF)
        .unwrap()
        .remove(0);
    assert_eq!(storemerge::run(&mut f1, Target::x86_64()), 0);
    let mut f2: Function = cranelift_reader::parse_functions(VOLATILE_CLIF)
        .unwrap()
        .remove(0);
    assert_eq!(storemerge::run(&mut f2, Target::x86_64()), 0);
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode_with_tls(clif: &str, tls_model: &str) -> String {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        b.set("tls_model", tls_model).unwrap();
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

    fn compile_vcode(clif: &str) -> String {
        compile_vcode_with_tls(clif, "elf_ie")
    }

    const TLS_GUARD_CLIF: &str = "
function %tls_guard(i64) system_v {
    gv0 = symbol colocated tls userextname0
    sig0 = (i64) system_v
    fn0 = colocated u0:1 sig0
block0(v0: i64):
    v1 = tls_value.i64 gv0
    v2 = uload8.i32 notrap v1+64
    v3 = iconst.i32 0
    v4 = icmp eq v2, v3
    brif v4, block1, block2
block1:
    v5 = load.i64 notrap v0
    store.i64 notrap v5, v1+40
    return
block2 cold:
    call fn0(v1)
    return
}
";

    #[test]
    fn tls_fs_honors_knob() {
        if let Ok(v) = std::env::var("WAVE2_CHILD_TLS") {
            let vc = compile_vcode(TLS_GUARD_CLIF);
            if v == "1" {
                assert!(vc.contains("elf_tls_ie_off"), "expected elf_tls_ie_off:\n{vc}");
                assert!(vc.contains("fs_cmp.i8"), "expected fs_cmp.i8:\n{vc}");
                assert!(vc.contains("fs_store.i64"), "expected fs_store.i64:\n{vc}");
                // Cold block2 still gets ordinary elf_tls_ie for the call arg.
                let block0 = vc.split("block1:").next().unwrap_or(&vc);
                assert!(!block0.contains("elf_tls_ie "), "fast path must not emit elf_tls_ie:\n{vc}");
                // General-dynamic TLS must NEVER use offset-only or %fs: ops.
                let gd = compile_vcode_with_tls(TLS_GUARD_CLIF, "elf_gd");
                assert!(!gd.contains("elf_tls_ie_off"), "elf_gd must not emit elf_tls_ie_off:\n{gd}");
                assert!(!gd.contains("fs_load"), "elf_gd must not emit fs_load:\n{gd}");
                assert!(!gd.contains("fs_store"), "elf_gd must not emit fs_store:\n{gd}");
                assert!(!gd.contains("fs_cmp"), "elf_gd must not emit fs_cmp:\n{gd}");
            } else {
                assert!(!vc.contains("elf_tls_ie_off"), "must stay off when =0:\n{vc}");
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::tls_fs_honors_knob")
                .env("WAVE2_CHILD_TLS", val)
                .env("PLIRON_X64_TLS_FS", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "tls_fs {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
