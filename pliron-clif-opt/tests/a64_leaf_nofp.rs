//! Tier 1 AArch64 leaf frame-pointer omission (`PLIRON_A64_LEAF_NOFP`):
//! frameless leaves (`FunctionCalls::None`, 0 clobbers, 0 fixed/outgoing
//! stack, non-Winch call conv) with `incoming_args_size > 0` (e.g. >8 integer
//! arguments, like CubeCL's 9-argument kernels, or >6 under `tail`) omit
//! `stp/mov/ldp x29, x30` and load stack arguments directly SP-relative,
//! while non-leaves and `preserve_frame_pointers = true` keep the linkage
//! frame.
// r[verify clif.vendor.abi]
#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::unwind::UnwindInfo;
use cranelift_codegen::settings::{self, Configurable};

fn compile_a64(clif: &str, preserve_fp: bool) -> (String, Option<UnwindInfo>) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set(
        "preserve_frame_pointers",
        if preserve_fp { "true" } else { "false" },
    )
    .unwrap();
    b.set("unwind_info", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let code = ctx.compiled_code().unwrap();
    let disasm = code.vcode.clone().unwrap();
    let unwind = code.create_unwind_info(&*isa).unwrap();
    (disasm, unwind)
}

const LEAF10_CLIF: &str = "
function %leaf10(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: i64):
    v10 = iadd v0, v8
    v11 = iadd v10, v9
    return v11
}
";

const TAIL_LEAF10_CLIF: &str = "
function %tail_leaf10(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 tail {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: i64):
    v10 = iadd v0, v8
    v11 = iadd v10, v9
    return v11
}
";

const NONLEAF9_CLIF: &str = "
function %nonleaf9(i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
    sig0 = (i64) -> i64 apple_aarch64
    fn0 = %callee sig0

block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64):
    v9 = call fn0(v8)
    v10 = iadd v9, v0
    return v10
}
";

#[test]
fn a64_leaf_with_stack_args_omits_fp_when_enabled() {
    let val = std::env::var("PLIRON_A64_LEAF_NOFP").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("a64_leaf_with_stack_args_omits_fp_when_enabled")
                .env("PLIRON_A64_LEAF_NOFP", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_A64_LEAF_NOFP={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    for (name, clif, want_mem_on) in [
        ("apple_aarch64", LEAF10_CLIF, "[sp]"),
        ("tail", TAIL_LEAF10_CLIF, "[sp, #16]"),
    ] {
        let (disasm, unwind) = compile_a64(clif, false);
        let has_push = disasm.contains("stp fp, lr") || disasm.contains("stp x29, x30");
        let has_pop = disasm.contains("ldp fp, lr") || disasm.contains("ldp x29, x30");
        if on {
            assert!(
                !has_push && !has_pop,
                "{name}: expected frameless 10-arg leaf with no fp/lr push/pop, got:\n{disasm}"
            );
            assert!(
                disasm.contains(want_mem_on),
                "{name}: expected SP-relative stack arg load at {want_mem_on}, got:\n{disasm}"
            );
        } else {
            assert!(
                has_push && has_pop,
                "{name}: expected linkage frame when PLIRON_A64_LEAF_NOFP=0, got:\n{disasm}"
            );
        }
        assert!(
            matches!(unwind, Some(UnwindInfo::SystemV(_))),
            "{name}: expected SystemV unwind info on frameless leaf"
        );
    }
}

#[test]
fn a64_nonleaf_and_preserve_fp_keep_linkage_frame() {
    let val = std::env::var("PLIRON_A64_LEAF_NOFP").ok();
    if val.is_none() {
        let st = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("a64_nonleaf_and_preserve_fp_keep_linkage_frame")
            .env("PLIRON_A64_LEAF_NOFP", "1")
            .status()
            .unwrap();
        assert!(st.success());
        return;
    }
    let (dis_nonleaf, _) = compile_a64(NONLEAF9_CLIF, false);
    assert!(
        dis_nonleaf.contains("stp fp, lr") || dis_nonleaf.contains("stp x29, x30"),
        "non-leaf must keep Darwin ARM64 frame record, got:\n{dis_nonleaf}"
    );

    let (dis_pfp, _) = compile_a64(LEAF10_CLIF, true);
    assert!(
        dis_pfp.contains("stp fp, lr") || dis_pfp.contains("stp x29, x30"),
        "preserve_frame_pointers=true must keep frame record, got:\n{dis_pfp}"
    );
}
