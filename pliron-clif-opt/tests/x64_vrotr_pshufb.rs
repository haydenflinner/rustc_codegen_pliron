//! `PLIRON_X64_VROTR_PSHUFB=1`: byte-aligned 32-bit lane vector rotates
//! `(x >>u r) | (x << l)` for `(r,l)` in `(8,24), (16,16), (24,8)` lower to
//! `pshufb` (SSSE3) / `vpshufb` (AVX2), including through `core_arch`'s
//! `i64x2`/`i64x4` `bor(bitcast, bitcast)` wrappers.

#[cfg(target_arch = "x86_64")]
mod x64 {
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode(clif: &str, feats: &[&str], bits: u32) -> String {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let mut fb = cranelift_codegen::isa::lookup(
            target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap(),
        )
        .unwrap();
        for f in feats {
            fb.enable(f).unwrap();
        }
        let isa = fb.finish(settings::Flags::new(b)).unwrap();
        cranelift_codegen::isa::x64::WIDE_VECTOR_BITS
            .store(bits, std::sync::atomic::Ordering::Relaxed);
        let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        cranelift_codegen::isa::x64::WIDE_VECTOR_BITS
            .store(128, std::sync::atomic::Ordering::Relaxed);
        ctx.compiled_code().unwrap().vcode.clone().unwrap()
    }

    fn rotr128(r: u32, l: u32, commuted: bool) -> String {
        let (a, b) = if commuted { ("v4", "v2") } else { ("v2", "v4") };
        format!(
            "function %r128(i32x4) -> i64x2 system_v {{
block0(v0: i32x4):
    v1 = iconst.i32 {r}
    v2 = ushr.i32x4 v0, v1
    v3 = iconst.i32 {l}
    v4 = ishl.i32x4 v0, v3
    v5 = bitcast.i64x2 little {a}
    v6 = bitcast.i64x2 little {b}
    v7 = bor.i64x2 v5, v6
    return v7
}}"
        )
    }

    fn rotr256(r: u32, l: u32) -> String {
        format!(
            "function %r256(i32x8) -> i64x4 system_v {{
block0(v0: i32x8):
    v1 = iconst.i32 {r}
    v2 = ushr.i32x8 v0, v1
    v3 = iconst.i32 {l}
    v4 = ishl.i32x8 v0, v3
    v5 = bitcast.i64x4 little v2
    v6 = bitcast.i64x4 little v4
    v7 = bor.i64x4 v5, v6
    return v7
}}"
        )
    }

    #[test]
    fn vrotr32_lowers_to_pshufb_and_vpshufb() {
        if let Ok(v) = std::env::var("VROTR_CHILD") {
            for (r, l) in [(8, 24), (16, 16), (24, 8)] {
                for comm in [false, true] {
                    let vc = compile_vcode(&rotr128(r, l, comm), &["has_ssse3"], 128);
                    if v == "1" {
                        assert!(vc.contains("pshufb"), "128 ({r},{l},{comm}) expected pshufb:\n{vc}");
                        assert!(!vc.contains("psrld"), "128 ({r},{l},{comm}) must not emit psrld:\n{vc}");
                    } else {
                        assert!(vc.contains("psrld"), "128 ({r},{l},{comm}) expected psrld when =0:\n{vc}");
                    }
                }
                let vc256 = compile_vcode(&rotr256(r, l), &["has_ssse3", "has_avx", "has_avx2"], 256);
                if v == "1" {
                    assert!(vc256.contains("vpshufb"), "256 ({r},{l}) expected vpshufb:\n{vc256}");
                    assert!(!vc256.contains("vpsrld"), "256 ({r},{l}) must not emit vpsrld:\n{vc256}");
                } else {
                    assert!(vc256.contains("vpsrld"), "256 ({r},{l}) expected vpsrld when =0:\n{vc256}");
                }
            }
            // Non-byte-aligned rotate (12, 20) must stay shifts + or even when =1.
            let vc12 = compile_vcode(&rotr128(12, 20, false), &["has_ssse3"], 128);
            assert!(vc12.contains("psrld") && !vc12.contains("pshufb"), "{vc12}");
            // Baseline SSE2 (no SSSE3) must stay shifts + or even when =1.
            let vc_sse2 = compile_vcode(&rotr128(16, 16, false), &[], 128);
            assert!(vc_sse2.contains("psrld") && !vc_sse2.contains("pshufb"), "{vc_sse2}");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (val, label) in [("0", "off"), ("1", "on")] {
            let out = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("x64::vrotr32_lowers_to_pshufb_and_vpshufb")
                .env("VROTR_CHILD", val)
                .env("PLIRON_X64_VROTR_PSHUFB", val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "vrotr_pshufb {label} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
