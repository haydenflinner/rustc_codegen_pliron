//! `TrapCode::NORETURN_CALL` (`PLIRON_NORETTRAP=1` lowering): the trap after
//! a call that cannot return is dropped at emission — when code follows
//! it, and, under `PLIRON_NORETUDF=1` (default) on non-Windows targets, at
//! a function end too — while an ordinary trap (`user2`, a may-return
//! callee) is kept.
//! A `try_call` whose continuation is such a lone trap emits nothing after
//! the call, and its dead continuation block emits nothing either.
//!
//! Compiles for the host ISA (or a pinned triple where the assertion is
//! OS-specific) and reads the trap and call-site records.
//! On an Apple-silicon Mac the x86-64 leg runs under Rosetta:
//! `cargo test --target x86_64-apple-darwin -p pliron-clif-opt --test noret_trap`.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::TrapCode;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, isa};

struct Out {
    /// (offset, code) of every emitted trap.
    traps: Vec<(u32, TrapCode)>,
    ret_addrs: Vec<u32>,
    len: u32,
}

impl Out {
    fn count(&self, code: TrapCode) -> usize {
        self.traps.iter().filter(|t| t.1 == code).count()
    }
    /// Traps sitting at a call's return address.
    fn after_call(&self, code: TrapCode) -> usize {
        self.traps
            .iter()
            .filter(|t| t.1 == code && self.ret_addrs.contains(&t.0))
            .count()
    }
}

/// x86 is not enabled in aarch64-host builds, so OS-pinned triples must
/// follow the host arch (the `.pdata`/DWARF distinction is per-OS, not
/// per-arch).
#[cfg(target_arch = "aarch64")]
const NONWINDOWS_TRIPLE: &str = "aarch64-unknown-linux-gnu";
#[cfg(not(target_arch = "aarch64"))]
const NONWINDOWS_TRIPLE: &str = "x86_64-unknown-linux-gnu";
#[cfg(target_arch = "aarch64")]
const WINDOWS_TRIPLE: &str = "aarch64-pc-windows-msvc";
#[cfg(not(target_arch = "aarch64"))]
const WINDOWS_TRIPLE: &str = "x86_64-pc-windows-msvc";

fn compile(src: &str) -> Out {
    compile_for(src, target_lexicon::Triple::host())
}

fn compile_for(src: &str, triple: target_lexicon::Triple) -> Out {
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let isa = isa::lookup(triple)
        .unwrap()
        .finish(settings::Flags::new(fb))
        .unwrap();
    let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut ctx = Context::for_function(func);
    let code = ctx
        .compile(&*isa, &mut ControlPlane::default())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let buf = &code.buffer;
    Out {
        traps: buf.traps().iter().map(|t| (t.offset, t.code)).collect(),
        ret_addrs: buf.call_sites().map(|c| c.ret_addr).collect(),
        len: buf.data().len() as u32,
    }
}

/// Three calls into a noreturn callee, each in its own block, then a
/// returning block: `trap CODE` after each call.
fn three_sites(code: &str) -> String {
    format!(
        "function %f(i32) -> i32 {{
    sig0 = (i32)
    fn0 = %die sig0
block0(v0: i32):
    brif v0, block1, block4
block1:
    v1 = iconst.i32 1
    brif v0, block2, block3
block2:
    call fn0(v1)
    trap {code}
block3:
    v2 = iconst.i32 2
    call fn0(v2)
    trap {code}
block4:
    v3 = iconst.i32 3
    v6 = iconst.i32 0
    v4 = icmp eq v0, v6
    brif v4, block5, block6
block5:
    call fn0(v3)
    trap {code}
block6:
    v5 = iconst.i32 7
    return v5
}}"
    )
}

#[test]
// r[verify clif.vendor.noret]
fn noreturn_trap_dropped_when_code_follows() {
    let o = compile(&three_sites("user250"));
    let n = o.count(TrapCode::NORETURN_CALL);
    // Under `PLIRON_NORETUDF` (default on) every one drops on
    // non-Windows, the function-end one included. On Windows the trap
    // ending the emitted function stays so the `.pdata` range covers
    // the call's return address.
    if cfg!(windows) {
        assert_eq!(n, 1, "{} NORETURN_CALL traps kept: {:?}", n, o.traps);
        assert_eq!(o.after_call(TrapCode::NORETURN_CALL), 1, "{:?}", o.traps);
        assert!(o.ret_addrs.iter().all(|&r| r < o.len), "{:?}", o.ret_addrs);
    } else {
        assert_eq!(n, 0, "{} NORETURN_CALL traps kept: {:?}", n, o.traps);
    }
    assert_eq!(o.ret_addrs.len(), 3);
}

#[test]
fn ordinary_trap_after_call_kept() {
    // `user2` is lowering's plain `unreachable`: the callee may return.
    let o = compile(&three_sites("user2"));
    let c = TrapCode::unwrap_user(2);
    assert_eq!(o.count(c), 3, "{:?}", o.traps);
    assert_eq!(o.after_call(c), 3, "{:?} / {:?}", o.traps, o.ret_addrs);
}

#[test]
fn noreturn_trap_dropped_at_function_end() {
    // `PLIRON_NORETUDF` default on a non-Windows target: unwind lookups
    // use `ret_addr - 1`, so the call's own address still resolves to
    // this frame.
    let o = compile_for(
        "function %f(i32) {
    sig0 = (i32)
    fn0 = %die sig0
block0(v0: i32):
    call fn0(v0)
    trap user250
}",
        NONWINDOWS_TRIPLE.parse().unwrap(),
    );
    assert_eq!(o.count(TrapCode::NORETURN_CALL), 0, "{:?}", o.traps);
}

#[test]
// r[verify clif.vendor.noretudf.win]
fn noreturn_trap_kept_at_function_end_windows() {
    // Windows `RtlLookupFunctionEntry` matches the raw return PC against
    // `[begin, end)` — no `ret_addr - 1`. A call at a function's end must
    // keep a byte after it or the frame resolves to nothing and the
    // OS unwind derails.
    let o = compile_for(
        "function %f(i32) {
    sig0 = (i32)
    fn0 = %die sig0
block0(v0: i32):
    call fn0(v0)
    trap user250
}",
        WINDOWS_TRIPLE.parse().unwrap(),
    );
    assert_eq!(o.count(TrapCode::NORETURN_CALL), 1, "{:?}", o.traps);
    assert_eq!(
        o.after_call(TrapCode::NORETURN_CALL),
        1,
        "{:?} / {:?}",
        o.traps,
        o.ret_addrs
    );
    // The kept byte pushes the function end past the return address:
    // `[begin, end)` covers it.
    assert!(o.ret_addrs.iter().all(|&r| r < o.len), "{:?}", o.ret_addrs);
}

#[test]
fn noreturn_trap_without_call_kept() {
    // The code only promises "right after a noreturn call"; without one
    // the trap stays.
    let o = compile(
        "function %f(i32) -> i32 {
block0(v0: i32):
    brif v0, block1, block2
block1:
    trap user250
block2:
    v1 = iconst.i32 7
    return v1
}",
    );
    assert_eq!(o.count(TrapCode::NORETURN_CALL), 1, "{:?}", o.traps);
}

/// An invoke of a noreturn callee: `try_call` whose normal return goes to
/// a lone trap, then code (the handler and a returning path).
fn invoke(code: &str) -> String {
    format!(
        "function %f(i64) -> i64 tail {{
    sig0 = (i64) tail
    fn0 = %die sig0
block0(v0: i64):
    brif v0, block1, block4
block1:
    try_call fn0(v0), sig0, block2(), [ default: block3(exn0) ]
block2:
    trap {code}
block3(v1: i64) cold:
    return v1
block4:
    v2 = iconst.i64 7
    return v2
}}"
    )
}

#[test]
fn noreturn_try_call_continuation_elided() {
    let o = compile(&invoke("user250"));
    assert_eq!(o.ret_addrs.len(), 1);
    // Nothing after the call: neither the inline continuation trap nor
    // the (dead) lone continuation block, and none survives elsewhere
    // under `PLIRON_NORETUDF` either.
    assert_eq!(o.after_call(TrapCode::NORETURN_CALL), 0, "{:?} / {:?}", o.traps, o.ret_addrs);
    assert_eq!(o.count(TrapCode::NORETURN_CALL), 0, "{:?}", o.traps);
}

#[test]
fn ordinary_try_call_continuation_kept() {
    let o = compile(&invoke("user2"));
    assert_eq!(o.after_call(TrapCode::unwrap_user(2)), 1, "{:?} / {:?}", o.traps, o.ret_addrs);
}
