//! `PLIRON_SHRINKWRAP_RETCALL=1` + `PLIRON_X30_NONPREF=1` + `PLIRON_TAILARGCOPY=2`:
//!
//! - Shrink-wrapping handles functions whose hot exits are register-only
//!   `return_call` (`tail_args_size == 0`), moving `stp fp, lr` / `ldp fp, lr`
//!   into the cold `call` block and emitting a bare `b callee` on the hot path.
//! - Soundness negative: if a `return_call` is reachable from (and not
//!   dominated by) the save block, shrink-wrapping bails out and keeps the
//!   full entry prologue + tail-call epilogue balanced.
//! - `PLIRON_TAILARGCOPY=2`: pass-through entry parameters forwarded at the
//!   exact same ABI argument position are not detached at `return_call`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_disasm(clif: &str) -> String {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: runs once before any compile in this test binary; honors env override for off-proof.
        unsafe {
            if std::env::var_os("PLIRON_SHRINKWRAP_RETCALL").is_none() {
                std::env::set_var("PLIRON_SHRINKWRAP_RETCALL", "1");
            }
            if std::env::var_os("PLIRON_X30_NONPREF").is_none() {
                std::env::set_var("PLIRON_X30_NONPREF", "1");
            }
            if std::env::var_os("PLIRON_TAILARGCOPY").is_none() {
                std::env::set_var("PLIRON_TAILARGCOPY", "2");
            }
        }
    });
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("is_pic", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-unknown-linux-musl")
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
fn shrinkwrap_retcall_emits_frameless_hot_tail_call() {
    let clif = r#"
function u0:0(i64, i64, i64, i64) -> i64 tail {
    sig0 = (i64, i64, i64) -> i64 tail
    sig1 = (i64, i64, i64, i64) -> i64 tail
    fn0 = colocated u0:1 sig0
    fn1 = colocated u0:2 sig1

block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = load.i64 notrap v0+40
    v5 = icmp ult v4, v3
    brif v5, block1, block2

block1:
    v6 = iconst.i64 1
    v7 = iadd v4, v6
    store.i64 notrap v7, v0+40
    return_call fn1(v0, v1, v2, v3)

block2 cold:
    v8 = call fn0(v0, v2, v3)
    return v8
}
"#;
    let d = compile_disasm(clif);
    // Entry block (before the first branch) must NOT emit `stp fp, lr`!
    let entry_part = d.split("block1:").next().unwrap_or(&d);
    assert!(
        !entry_part.contains("stp fp, lr"),
        "expected entry block to be frameless under PLIRON_SHRINKWRAP_RETCALL=1:\n{d}"
    );
    // Cold block MUST still set up and tear down the frame around `bl`.
    assert!(
        d.contains("stp fp, lr"),
        "expected cold call block to keep frame setup:\n{d}"
    );
    // Hot return_call block must NOT emit `ldp fp, lr`.
    let b1 = d
        .split("block1:")
        .nth(1)
        .and_then(|s| s.split("block2:").next())
        .unwrap_or("");
    assert!(
        !b1.contains("ldp fp, lr"),
        "expected hot return_call block to omit frame restore:\n{d}"
    );
}

#[test]
fn shrinkwrap_retcall_bails_when_retcall_reachable_from_save() {
    // `block1` calls `fn0`, then jumps to `block2` which is also reached from
    // `block0` and ends in `return_call`. Because `block2` is reachable from
    // the save block (`block1`) but NOT dominated by it, shrink-wrapping must
    // bail out and keep `stp fp, lr` in the entry block!
    let clif = r#"
function u0:0(i64, i64, i64, i64) -> i64 tail {
    sig0 = (i64) -> i64 tail
    sig1 = (i64, i64, i64, i64) -> i64 tail
    fn0 = colocated u0:1 sig0
    fn1 = colocated u0:2 sig1

block0(v0: i64, v1: i64, v2: i64, v3: i64):
    brif v3, block1, block2(v0)

block1:
    v4 = call fn0(v0)
    v5 = iadd v4, v1
    v6 = iadd v5, v2
    v7 = iadd v6, v3
    v8 = iadd v7, v4
    jump block2(v8)

block2(v9: i64):
    v10 = load.i64 notrap v9
    v11 = iadd v10, v1
    v12 = iadd v11, v2
    v13 = iadd v12, v3
    store.i64 notrap v13, v9
    return_call fn1(v9, v1, v2, v3)
}
"#;
    let d = compile_disasm(clif);
    let entry_part = d.split("block1:").next().unwrap_or(&d);
    assert!(
        entry_part.contains("stp fp, lr"),
        "expected shrink-wrap to bail out when return_call is reachable from save without dominance:\n{d}"
    );
}
