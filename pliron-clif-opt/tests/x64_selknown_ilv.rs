//! Regression tests for:
//! - `PLIRON_VEC_ILV_SSE2_GUARD=1`: on baseline x86-64 (`sse2_only`), refuse
//!   narrow (`eb < 4`) interleave groups that lower to the 60-insn software
//!   `__cranelift_x86_pshufb` libcall, while keeping `eb >= 4` (`f64`/`i32`)
//!   interleave groups enabled (native SSE2 `shufpd`/`shufps`/`punpck*`).
//! - `PLIRON_SELKNOWN_VEC_PROBE=1`: on x86-64, speculatively fold exit-edge
//!   `select`s inside `s_loopvec` and commit ONLY when `loopvec` actually
//!   vectorizes a loop (leaving non-vectorizable loops untouched).

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::loopvec::{WideCaps, run as run_loopvec};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

// 3-channel u8 copy/deinterleave-interleave loop (eb = 1, stride = 3).
const RGB_U8_ILV: &str = "
function %rgb(i64, i64, i64) system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = icmp ult v3, v2
    brif v4, block1(v3), block2
block1(v5: i64):
    v6 = iconst.i64 3
    v7 = imul v5, v6
    v8 = iadd v0, v7
    v9 = iadd v1, v7
    v10 = iconst.i64 1
    v11 = iadd v8, v10
    v12 = iconst.i64 2
    v13 = iadd v8, v12
    v14 = iadd v9, v10
    v15 = iadd v9, v12
    v16 = load.i8 notrap v8
    v17 = load.i8 notrap v11
    v18 = load.i8 notrap v13
    store.i8 notrap v16, v9
    store.i8 notrap v17, v14
    store.i8 notrap v18, v15
    v19 = iadd v5, v10
    v20 = icmp ult v19, v2
    brif v20, block1(v19), block2
block2:
    return
}";

// 3-channel f32 copy/deinterleave-interleave loop (eb = 4, stride = 3):
// CicpRgb::cast_pixels_by_layout `st3` shape.
const RGB_F32_ILV: &str = "
function %rgb_f32(i64, i64, i64) system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = icmp ult v3, v2
    brif v4, block1(v3), block2
block1(v5: i64):
    v6 = iconst.i64 12
    v7 = imul v5, v6
    v8 = iadd v0, v7
    v9 = iadd v1, v7
    v10 = iconst.i64 4
    v11 = iadd v8, v10
    v12 = iconst.i64 8
    v13 = iadd v8, v12
    v14 = iadd v9, v10
    v15 = iadd v9, v12
    v16 = load.f32 notrap v8
    v17 = load.f32 notrap v11
    v18 = load.f32 notrap v13
    store.f32 notrap v16, v9
    store.f32 notrap v17, v14
    store.f32 notrap v18, v15
    v19 = iconst.i64 1
    v20 = iadd v5, v19
    v21 = icmp ult v20, v2
    brif v21, block1(v20), block2
block2:
    return
}";

// 2-channel f64 interleaved loop (eb = 8, stride = 2): fft_f64 shape.
const CPLX_F64_ILV: &str = "
function %cplx(i64, i64, i64) system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = icmp ult v3, v2
    brif v4, block1(v3), block2
block1(v5: i64):
    v6 = iconst.i64 16
    v7 = imul v5, v6
    v8 = iadd v0, v7
    v9 = iadd v1, v7
    v10 = iconst.i64 8
    v11 = iadd v8, v10
    v12 = iadd v9, v10
    v13 = load.f64 notrap v8
    v14 = load.f64 notrap v11
    v15 = fadd v13, v14
    v16 = fsub v13, v14
    store.f64 notrap v15, v9
    store.f64 notrap v16, v12
    v17 = iconst.i64 1
    v18 = iadd v5, v17
    v19 = icmp ult v18, v2
    brif v19, block1(v18), block2
block2:
    return
}";

fn run_ilv(src: &str, sse2_only: bool) -> usize {
    let mut f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = Analysis::default();
    let tcfg = TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    };
    let wc = WideCaps {
        vbits: 128,
        fma: false,
        avx512bw: false,
        sse2_only,
        ..WideCaps::BASE
    };
    run_loopvec(
        &mut f,
        &mut an,
        "t",
        &FxHashSet::default(),
        tcfg,
        true,
        true,
        true,
        &FxHashMap::default(),
        wc,
    )
}

#[test]
fn ilv_sse2_guard_blocks_narrow_keeps_wide() {
    if let Ok(v) = std::env::var("ILV_SSE2_CHILD") {
        let on = v == "1";
        let k_u8_sse2 = run_ilv(RGB_U8_ILV, true);
        let k_u8_ssse3 = run_ilv(RGB_U8_ILV, false);
        let k_f32_3_sse2 = run_ilv(RGB_F32_ILV, true);
        let k_f32_3_ssse3 = run_ilv(RGB_F32_ILV, false);
        let k_f64_sse2 = run_ilv(CPLX_F64_ILV, true);
        if on {
            assert_eq!(k_u8_sse2, 0, "sse2_only narrow u8 ILV must be refused when guard=1");
            assert_eq!(k_f32_3_sse2, 0, "sse2_only s=3 f32 ILV must be refused when guard=1");
        } else {
            assert!(k_u8_sse2 > 0, "sse2_only narrow u8 ILV should fire when guard=0");
            assert!(k_f32_3_sse2 > 0, "sse2_only s=3 f32 ILV should fire when guard=0");
        }
        assert!(k_u8_ssse3 > 0, "ssse3 narrow u8 ILV must stay enabled");
        assert!(k_f32_3_ssse3 > 0, "ssse3 s=3 f32 ILV must stay enabled");
        assert!(k_f64_sse2 > 0, "sse2_only f64 (s=2, eb=8) ILV must stay enabled");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("ilv_sse2_guard_blocks_narrow_keeps_wide")
            .env("ILV_SSE2_CHILD", val)
            .env("PLIRON_VEC_ILV", "1")
            .env("PLIRON_VEC_ILV_SSE2_GUARD", val)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ilv_sse2_guard={val} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
