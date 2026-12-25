//! aarch64 `PLIRON_A64_TLSOUT=1`: the ELF TLSDESC sequence (`ElfTlsGetAddr`)
//! ended in `add x0, x0, tmp`, its result fixed in x0, so a TLS address live
//! across a call took `mov x20, x0` after it (tokio's `TaskIdGuard::enter`
//! and every other thread-local access; LLVM adds into x20 directly). With
//! the knob the last `add` writes a free register: no `mov` out of x0. The
//! address is checked by its uses: both accesses go through the register
//! the sequence wrote.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const CLIF: &str = "
function %f(i64) -> i64 {
    gv0 = symbol colocated tls %tv
    sig0 = () system_v
    fn0 = %g sig0
block0(v0: i64):
    v1 = tls_value.i64 gv0
    v2 = load.i64 notrap aligned v1+40
    call fn0()
    store notrap aligned v0, v1+40
    return v2
}
";

fn vcode(tlsout: &str) -> String {
    unsafe { std::env::set_var("PLIRON_A64_TLSOUT", tlsout) };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("tls_model", "elf_gd").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-unknown-linux-gnu")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(CLIF).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// Whether the line after the TLS sequence copies its result out of x0.
fn mov_after_tls(asm: &str) -> bool {
    let ls: Vec<&str> = asm.lines().map(str::trim).collect();
    let i = ls.iter().position(|l| l.starts_with("elf_tls_get_addr")).expect("no TLS sequence");
    let w: Vec<&str> = ls[i + 1].split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
    w.len() == 3 && w[0] == "mov" && w[2] == "x0"
}

// One test: the knob is read once per process (a `OnceLock`).
#[test]
fn tls_address_lands_in_a_free_register() {
    let on = vcode("1");
    assert!(on.contains("elf_tls_get_addr_out"), "{on}");
    let out = on
        .lines()
        .find(|l| l.contains("elf_tls_get_addr_out"))
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|r| r.trim_end_matches(','))
        .unwrap()
        .to_string();
    assert_ne!(out, "x0", "{on}");
    assert!(!mov_after_tls(&on), "{on}");
    // Both accesses use the sequence's own result register.
    let uses = on.lines().filter(|l| (l.contains("ldr") || l.contains("str")) && l.contains(&format!("[{out}"))).count();
    assert_eq!(uses, 2, "{on}");
}
