//! `PLIRON_EXITPOST` (vendored compile path, after the egraph, default on for aarch64) and
//! `PLIRON_NEGNOT` (vendored egraph rule, default on). Rayon's
//! `partition_in_blocks` swap loop: the exit block read the counter's old
//! value while the back edge passed the new one, so the two could not share
//! a register (`b.ls exit; mov; b top`); and `ptr.sub(i + 1)` cost `add; neg`.
//!
//! Both knobs are read once per process; every test here runs with them on.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile(clif: &str) -> (String, Function) {
    unsafe {
        std::env::set_var("PLIRON_EXITPOST", "1");
        std::env::set_var("PLIRON_NEGNOT", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let v = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    (v, ctx.func.clone())
}

fn reg_moves(asm: &str) -> usize {
    asm.lines()
        .filter(|l| {
            let w: Vec<&str> = l.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
            w.len() == 3 && w[0] == "mov" && w[1].starts_with('x') && w[2].starts_with('x')
        })
        .count()
}

/// The exit reads `i` (the old counter) while the back edge passes `i + 1`.
const EXIT_READ: &str = "
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v2)
block1(v3: i64):
    v4 = iadd v0, v3
    istore8 notrap v3, v4
    v6 = iconst.i64 1
    v7 = iadd v3, v6
    v8 = icmp ult v7, v1
    brif v8, block1(v7), block2
block2:
    v9 = iadd v3, v0
    return v9
}";

#[test]
fn exit_read_goes_through_the_incremented_counter() {
    let (asm, func) = compile(EXIT_READ);
    // The exit block reads `v7 - 1`, so `v3` dies at the increment.
    let block2 = func.layout.blocks().last().unwrap();
    let reads_old = func
        .layout
        .block_insts(block2)
        .any(|i| func.dfg.inst_args(i).iter().any(|&a| func.dfg.resolve_aliases(a) == func.dfg.block_params(func.layout.blocks().nth(1).unwrap())[0]));
    assert!(!reads_old, "{}", func.display());
    assert_eq!(reg_moves(&asm), 0, "{asm}");
}

#[test]
fn neg_of_inc_is_not() {
    let (asm, _) = compile("
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    v4 = ineg v3
    v9 = iconst.i64 2
    v5 = ishl v4, v9
    v6 = iadd v1, v5
    v7 = load.i32 notrap v6
    v8 = uextend.i64 v7
    return v8
}");
    assert!(asm.lines().any(|l| l.trim_start().starts_with("mvn") || l.trim_start().starts_with("orn")), "{asm}");
    assert!(!asm.lines().any(|l| l.trim_start().starts_with("neg") || l.trim_start().starts_with("sub")), "{asm}");
}
