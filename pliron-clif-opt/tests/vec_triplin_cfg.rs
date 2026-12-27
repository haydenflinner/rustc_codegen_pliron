//! `PLIRON_VEC_TRIPLIN_CFG=1`: `SHORTUNROLL` must forward single-predecessor
//! block params via `fwd_param` when evaluating constant trip counts (e.g.
//! `bcheck`-split loop preheaders hiding `iv0 = 0`, which left `png`'s
//! `chunks_exact(32)` `Paeth` loop scalar on wasm32 with `trip <= 33`).

use std::process::Command;

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{self, WideCaps};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

/// Post-tested 32-byte copy loop entered through a single-predecessor
/// `bcheck`-style guard block (`block1`) that forwards `v2 = 0` as `v4`.
const SRC: &str = r#"
function u0:0(i32, i32, i32) -> i32 system_v {
block0(v0: i32, v1: i32, v20: i32):
    v2 = iconst.i32 0
    v3 = iconst.i32 32
    jump block1(v2)

block1(v4: i32):
    v21 = iconst.i32 0
    v22 = icmp ne v20, v21
    brif v22, block2(v4), block4

block2(v5: i32):
    v6 = iadd v0, v5
    v7 = load.i8 notrap v6
    v8 = iadd v1, v5
    store notrap v7, v8
    v9 = iconst.i32 1
    v10 = iadd v5, v9
    v11 = icmp ult v10, v3
    brif v11, block2(v10), block3

block3:
    v12 = iconst.i32 1
    return v12

block4:
    v13 = iconst.i32 0
    return v13
}
"#;

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U32,
        page_size_align_log2: 16,
    }
}

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("verifier failed: {e}\n{}", f.display()));
}

fn run_vec(f: &mut Function) -> usize {
    let mut na = FxHashSet::default();
    let v0 = f.dfg.block_params(f.layout.entry_block().unwrap())[0];
    let v1 = f.dfg.block_params(f.layout.entry_block().unwrap())[1];
    na.insert(v0);
    na.insert(v1);
    loopvec::run(
        f,
        &mut Analysis::default(),
        "triplin_cfg_test",
        &na,
        tcfg(),
        true,
        true,
        true,
        &FxHashMap::default(),
        WideCaps::BASE,
    )
}

fn run_sub(name: &str, cfg_val: &str) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .arg("--exact")
        .arg(name)
        .arg("--nocapture")
        .env("PLIRON_VEC_TRIPLIN_CFG_CHILD", "1")
        .env("PLIRON_VEC_SHORTUNROLL", "1")
        .env("PLIRON_VEC_TRIPLIN", "1")
        .env("PLIRON_VEC_TRIPLIN_CFG", cfg_val)
        .output()
        .unwrap();
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), s)
}

#[test]
fn triplin_cfg_on_vectorizes_through_preheader_param() {
    if std::env::var_os("PLIRON_VEC_TRIPLIN_CFG_CHILD").is_none() {
        let (ok, out) = run_sub("triplin_cfg_on_vectorizes_through_preheader_param", "1");
        assert!(ok, "child =1 failed:\n{out}");
        return;
    }
    let orig = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = orig.clone();
    let n = run_vec(&mut f);
    assert!(n > 0, "expected vectorization with PLIRON_VEC_TRIPLIN_CFG=1:\n{}", f.display());
    verify(&f);
    let txt = f.display().to_string();
    assert!(
        txt.contains("load.i8x16"),
        "expected load.i8x16:\n{txt}"
    );
    let cfg = Config {
        trials: 8,
        fuel: 200_000,
        seed: 11,
    };
    check(&orig, &f, &Facts::default(), &cfg)
        .unwrap_or_else(|m| panic!("diffcheck mismatch: {m:?}\n{}", f.display()));
}

#[test]
fn triplin_cfg_off_keeps_scalar() {
    if std::env::var_os("PLIRON_VEC_TRIPLIN_CFG_CHILD").is_none() {
        let (ok, out) = run_sub("triplin_cfg_off_keeps_scalar", "0");
        assert!(ok, "child =0 failed:\n{out}");
        return;
    }
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let n = run_vec(&mut f);
    assert_eq!(
        n,
        0,
        "expected PLIRON_VEC_TRIPLIN_CFG=0 to stay scalar:\n{}",
        f.display()
    );
}
