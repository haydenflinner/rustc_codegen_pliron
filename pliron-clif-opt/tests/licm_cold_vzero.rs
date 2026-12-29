//! Regression test for `PLIRON_LICM_KEEP_COLD_VZERO=1`: do not hoist an
//! all-zero `vconst` out of a non-header (guarded/cold) loop block onto the
//! loop preheader (`tokio::mpsc::list::Rx::pop` fast-path `pxor xmm0, xmm0`).
//!
//! `pliron_cfg` parses env vars once per process, so this lives in its own
//! test binary and checks both `=1` and `=0`.

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::licm::{self, LicmOpts};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};

const COLD_VZERO_CLIF: &str = "
function %f(i64, i64) system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 16
    jump block1(v0)

block1(v10: i64):
    v11 = icmp eq v10, v1
    brif v11, block3, block2

block2:
    v12 = vconst.i32x4 0x00000000000000000000000000000000
    store notrap v12, v10
    v13 = iadd v10, v2
    jump block1(v13)

block3:
    return
}";

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

fn block_of_vconst(f: &Function) -> String {
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::Vconst {
                return format!("{b}");
            }
        }
    }
    panic!("missing vconst:\n{f}");
}

#[test]
fn keeps_cold_all_zero_vconst_out_of_preheader() {
    if std::env::var_os("PLIRON_LICM_KEEP_COLD_VZERO").is_none() {
        unsafe { std::env::set_var("PLIRON_LICM_KEEP_COLD_VZERO", "1") };
    }
    let want_on = std::env::var("PLIRON_LICM_KEEP_COLD_VZERO").as_deref() == Ok("1");
    let mut f = parse_functions(COLD_VZERO_CLIF).unwrap().remove(0);
    let mut an = Analysis::default();
    let _ = licm::run(
        &mut f,
        &mut an,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        false,
        LicmOpts::default(),
    );
    verify(&f);
    let blk = block_of_vconst(&f);
    if want_on {
        assert_eq!(blk, "block2", "expected zero vconst to stay in cold block2:\n{f}");
    } else {
        assert_eq!(blk, "block0", "expected zero vconst hoisted to block0 when off:\n{f}");
    }
}
