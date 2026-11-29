//! A spilled GOT-load vreg must be reloaded from its spill slot, not
//! re-materialized (`PLIRON_REMATGOT=0`; vendored Cranelift, aarch64
//! `MachInst::rematerialize`).
//!
//! Re-materializing `LoadExtNameGot` re-executes `adrp`+GOT-`ldr` at the
//! reload — two instructions, the second a memory load depending on the
//! first — where the spill reload it replaces is a single `ldr`. Worse,
//! it exactly cancels any loop-invariant symbol hoisting under spill
//! pressure: the hoisted table base spills, and every iteration re-runs
//! the GOT load the hoist had removed from the loop (brotli
//! `EstimateBitCostsForLiterals`, see `elabkeep_sym.rs`).
//!
//! The knob is read once per process (`OnceLock`), so this binary sets
//! it before its first compile and every test here runs with it on.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    // SAFETY: every test sets the same value before any compile reads
    // it; nothing else in this binary reads the env.
    unsafe {
        std::env::set_var("PLIRON_REMATGOT", "0");
    }
    let mut b = settings::builder();
    // `none`: no egraph, which would re-place the materializations.
    b.set("opt_level", "none").unwrap();
    b.set("is_pic", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// More non-colocated symbol addresses than callee-saved registers live
/// across a call in a loop: some spill. Materialized in the entry (the
/// position the pipeline's licm leaves them in), each is used after the
/// call every iteration.
fn syms_across_call(n: usize) -> String {
    let gvs: String = (0..n).map(|i| format!("    gv{} = symbol userextname{}\n", i, i)).collect();
    let defs: String = (0..n).map(|i| format!("    v1{:02} = symbol_value.i64 gv{}\n", i, i)).collect();
    // Chain the uses through the call result so every symbol is live
    // across the call and needed every iteration.
    let mut prev = "v5".to_string();
    let mut uses = String::new();
    for i in 0..n {
        uses.push_str(&format!("    v2{:02} = iadd {}, v1{:02}\n", i, prev, i));
        prev = format!("v2{:02}", i);
    }
    format!(
        "function %f(i64, i64) -> i64 apple_aarch64 {{
    sig0 = (i64) -> i64 apple_aarch64
    fn0 = %g sig0
{gvs}block0(v0: i64, v1: i64):
{defs}    v3 = iconst.i64 0
    jump block1(v3, v3)
block1(v30: i64, v31: i64):
    v5 = call fn0(v30)
{uses}    v40 = iadd v31, {prev}
    v41 = iconst.i64 1
    v42 = iadd v30, v41
    v43 = icmp ult v42, v1
    brif v43, block1(v42, v40), block2(v40)
block2(v50: i64):
    return v50
}}"
    )
}

#[test]
fn got_reloads_are_spill_loads_not_rematerializations() {
    let n = 18;
    let a = asm(&syms_across_call(n));
    // The loop body is the block with the call. A spilled table symbol
    // must be reloaded from its slot there; with the remat the block
    // re-executes `load_ext_name_got` (`adrp`+GOT-`ldr`) for each of the
    // 10 that spill in this shape — per iteration, exactly the cost a
    // loop-invariant hoist is meant to remove. (Counting the whole
    // vcode cannot tell: with the remat the dead-store elimination
    // drops the entry materializations and the total is conserved.)
    let lines: Vec<&str> = a.lines().collect();
    let is_label = |l: &str| {
        let t = l.trim();
        t.starts_with("block") && t.split(';').next().is_some_and(|h| h.trim_end().ends_with(':'))
    };
    let call_at = lines.iter().position(|l| l.trim_start().starts_with("blr ")).expect("call");
    let mut inloop = 0;
    let mut reloads = 0;
    for x in &lines[call_at..] {
        let xt = x.trim_start();
        if is_label(x) {
            break;
        }
        if xt.contains("load_ext_name_got") && xt.contains("userextname") {
            inloop += 1;
        }
        if xt.starts_with("ldr ") && xt.contains("[sp") {
            reloads += 1;
        }
    }
    assert_eq!(inloop, 0, "GOT loads re-materialized in the loop:\n{a}");
    // And the loop really does reload from the stack: the shape is
    // worthless if everything happened to fit in registers.
    assert!(reloads >= n / 2, "only {reloads} spill reloads — the shape did not spill:\n{a}");
}
