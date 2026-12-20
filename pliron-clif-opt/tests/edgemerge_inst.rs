//! Regression test for `PLIRON_EDGEMERGE_INST`: merging identical
//! pure non-branching multi-instruction edge blocks (`mov #imm`, `mov #0`,
//! `LoadExtName`, etc.) that `Edit::Move`-only `EDGEMERGE` skips.

use std::process::Command;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use target_lexicon::Triple;

const CHILD_ENV: &str = "PLIRON_EDGEMERGE_INST_CHILD";

fn build_isa() -> std::sync::Arc<dyn isa::TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    isa::lookup(Triple::host()).unwrap().finish(flags).unwrap()
}

fn compile_len(func: Function) -> usize {
    let isa = build_isa();
    let mut ctx = Context::for_function(func);
    let mut cp = ControlPlane::default();
    let code = ctx.compile(&*isa, &mut cp).expect("compile failed");
    code.code_buffer().len()
}

fn test_clif() -> String {
    let cc = if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        "apple_aarch64"
    } else {
        "system_v"
    };
    // Multiple jump-table arms materialize the same non-zero immediate and
    // jump to a shared merge block with a side-effecting store so the arms
    // are not collapsed into bare jumps.
    format!(
        "\
function %edge_inst(i64, i32, i64) -> i64 {cc} {{
block0(v0: i64, v1: i32, v2: i64):
    br_table v1, block1, [block2, block3, block4, block5, block6]

block1:
    store.i64 notrap v2, v0+0
    v10 = iconst.i64 0x123456
    v11 = iconst.i64 0
    jump block9(v10, v11)

block2:
    v20 = iconst.i64 0x123456
    v21 = iconst.i64 0
    jump block9(v20, v21)

block3:
    v30 = iconst.i64 0x123456
    v31 = iconst.i64 0
    jump block9(v30, v31)

block4:
    v40 = iconst.i64 0x123456
    v41 = iconst.i64 0
    jump block9(v40, v41)

block5:
    v50 = iconst.i64 0x123456
    v51 = iconst.i64 0
    jump block9(v50, v51)

block6:
    v60 = iconst.i64 0x999999
    v61 = iconst.i64 1
    jump block9(v60, v61)

block9(v90: i64, v91: i64):
    v92 = iadd v90, v91
    v93 = iadd v92, v2
    return v93
}}"
    )
}

#[test]
fn edgemerge_inst_shrinks_identical_const_arms() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let src = test_clif();
        let func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
        println!("LEN={}", compile_len(func));
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let run = |em: &str, mode: &str| -> usize {
        let out = Command::new(&exe)
            .arg("--exact")
            .arg("edgemerge_inst_shrinks_identical_const_arms")
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .env("PLIRON_EDGEMERGE", em)
            .env("PLIRON_EDGEMERGE_INST", mode)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let s = String::from_utf8(out.stdout).unwrap();
        s.lines()
            .find_map(|l| l.strip_prefix("LEN="))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("missing LEN in:\n{s}"))
    };
    let off = run("3", "0");
    let m1 = run("3", "1");
    let m2 = run("3", "2");
    // Must not panic when PLIRON_EDGEMERGE != 3 (where `in_loop` used to be empty).
    let m2_em1 = run("1", "2");
    let m2_em2 = run("2", "2");
    assert!(m1 < off, "EDGEMERGE_INST=1 did not shrink code: {off} -> {m1}");
    assert!(m2 < off, "EDGEMERGE_INST=2 did not shrink code: {off} -> {m2}");
    assert!(m2_em1 < off, "EDGEMERGE=1 EDGEMERGE_INST=2 did not shrink code: {off} -> {m2_em1}");
    assert!(m2_em2 < off, "EDGEMERGE=2 EDGEMERGE_INST=2 did not shrink code: {off} -> {m2_em2}");
    eprintln!(
        "edgemerge_inst: off={off} B, m1={m1} B ({} B), m2={m2} B ({} B), em1/m2={m2_em1} B, em2/m2={m2_em2} B",
        m1 as isize - off as isize,
        m2 as isize - off as isize
    );
}
