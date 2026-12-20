//! Regression test for `TAILDUP`-spliced instructions entering `EMITCSE`
//! before `apply_allocs` populated `preg_ops[ix.index()]` (`pulldown-cmark`
//! and `regex` aarch64 PGO miscompiles, 2026-12-19).
//!
//! Previously, `apply_allocs` for spliced `TAILDUP` copies only ran inside
//! `if I::SUPPORTS_RELOADFOLD && RELOADFOLD`, which is x86-64-only. On
//! `aarch64` (and on x86-64 with `PLIRON_X64_RELOADFOLD=0`), a `TAILDUP`
//! source block emitted later in `final_order` or skipped by `EDGEMERGE`
//! entered `EMITCSE` with empty `preg_ops[ix.index()].1`, so `EMITCSE`
//! kept a stale `mirror[preg] = slot` across the spliced write and deleted
//! a live reload/store.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use std::process::Command;

#[cfg(target_arch = "aarch64")]
const TRIPLE: &str = "aarch64-unknown-linux-gnu";
#[cfg(target_arch = "x86_64")]
const TRIPLE: &str = "x86_64-unknown-linux-gnu";

const CLIF: &str = r#"
function %f(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
    sig0 = (i64) -> i64
    fn0 = %ext sig0

block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: i64, v10: i64):
    v12 = call fn0(v1)
    v13 = iconst.i64 0
    v14 = icmp eq v0, v13
    brif v14, block4(v1, v10), block5

block5:
    v15 = iconst.i64 512
    v16 = icmp ult v0, v15
    brif v16, block1, block2

block1:
    v20 = iadd v12, v2
    v21 = iadd v20, v3
    jump block3(v12, v21)

block2:
    v30 = isub v12, v4
    v31 = iadd v30, v5
    jump block3(v12, v31)

block3(v40: i64, v41: i64):
    v42 = iadd v40, v6
    v43 = isub v42, v41
    jump block4(v43, v12)

block4(v50: i64, v51: i64):
    v52 = iadd v50, v51
    v53 = iadd v52, v8
    v54 = iadd v53, v9
    v55 = iadd v54, v0
    v56 = iadd v55, v1
    v57 = iadd v56, v2
    v58 = iadd v57, v3
    return v58
}
"#;

fn compile_vcode(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let triple: target_lexicon::Triple = TRIPLE.parse().unwrap();
    let isa = cranelift_codegen::isa::lookup(triple)
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn emit_child_probe() {
    if std::env::var_os("PLIRON_TD_EMITCSE_CHILD").is_none() {
        return;
    }
    print!("{}", compile_vcode(CLIF));
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn taildup_spliced_insts_populate_preg_ops_before_emitcse() {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--exact", "emit_child_probe", "--nocapture"])
        .env("PLIRON_TD_EMITCSE_CHILD", "on")
        .env("PLIRON_TAILDUP", "4")
        .env("PLIRON_TAILDUP_DBG", "1")
        .env("PLIRON_EMITCSE", "1")
        .env("PLIRON_X64_RELOADFOLD", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("ok=true"),
        "expected TAILDUP to match an eligible block, stderr was:\n{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.is_empty(), "expected non-empty vcode output");
}
