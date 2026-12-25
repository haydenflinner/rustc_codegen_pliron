//! aarch64 `PLIRON_SHRINKWRAP_FRAME=2`: `=1` for a function whose frame is
//! the frame record alone (a call, no callee saves), which shrink-wrapping
//! skipped as having nothing to move (the repro of `aarch64_swframe.rs`
//! with the value not live across the call). As there:
//!
//! shrink-wrapping moved the callee
//! saves and the frame allocation to the save block but kept the frame
//! record (`stp x29, x30, [sp, #-16]!; mov x29, sp`) at the entry, so an
//! early return still paid `stp; mov; ldp` (tokio's
//! `<RestoreOnPending as Drop>::drop`: 7 instructions on the path where
//! LLVM's is `ldrb; cbz; ret`). With the knob the frame record goes with
//! the saves and the early return is a bare `ret`. The unwind information
//! must still be built (the frame record's CFI now sits at the save block).

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const CLIF: &str = "
function %f(i64, i64) -> i64 {
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
block0(v0: i64, v1: i64):
    brif v0, block2, block1
block1:
    v2 = iconst.i64 7
    return v2
block2:
    v3 = call fn0(v1)
    v5 = iconst.i64 3
    v4 = iadd v3, v5
    return v4
}
";

fn compile(frame: &str) -> String {
    unsafe {
        std::env::set_var("PLIRON_SHRINKWRAP_FRAME", frame);
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("unwind_info", "true").unwrap();
    b.set("preserve_frame_pointers", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-unknown-linux-gnu")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(CLIF).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.create_unwind_info(&*isa).unwrap().expect("no unwind info");
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

// One test: the knob is read once per process (a `OnceLock`).
#[test]
fn frame_record_alone_moves_to_the_save_block() {
    let asm = compile("2");
    let ls: Vec<&str> = asm.lines().map(str::trim).filter(|l| !l.is_empty() && !l.ends_with(':')).collect();
    assert!(!ls[0].starts_with("stp fp, lr"), "the entry still pushes the frame record:\n{asm}");
    assert!(asm.contains("stp fp, lr"), "the calling path lost its frame record:\n{asm}");
    // Exactly one return tears down the frame record: the calling path's.
    let rets = ls.iter().filter(|l| **l == "ret").count();
    let ldps = ls.iter().filter(|l| l.starts_with("ldp fp, lr")).count();
    assert_eq!(rets, 2, "{asm}");
    assert_eq!(ldps, 1, "the early return must be a bare `ret`:\n{asm}");
    // The bare `ret` follows the early path's constant, not a restore.
    let i = ls.iter().position(|l| l.contains("#7")).expect("no early return constant");
    assert_eq!(ls[i + 1], "ret", "{asm}");
}
