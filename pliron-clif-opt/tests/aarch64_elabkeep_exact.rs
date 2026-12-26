//! `PLIRON_ELABKEEP_EXACT` (vendored elaborator): `ELABKEEP`'s operand
//! rule asks whether an operand is used inside the loop by the loops of its
//! uses, not by its first three use blocks. Without it a value used in
//! four or more blocks counts as used in every loop: the hoisted
//! `load readonly can_move v0+100` and `(hstart + hlen) - nlen` of memchr's
//! Rabin-Karp loop (`self` and the haystack are read all over the function)
//! went back into the loop body, a reload and two ALU ops per byte.
//!
//! The knob is read once per process (`OnceLock`), so the test sets it
//! before its first compile.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_ELABKEEP_EXACT", "1") };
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
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

// A rolling-hash search loop after four blocks that read `v0` (the
// searcher) and `v1`/`v2` (the haystack): the hash factor at `v0+100` and
// the end pointer were hoisted ahead of the loop by the pipeline. A hash
// hit calls the byte compare (memchr keeps `is_equal_raw` a call).
const ROLL: &str = "
function %f(i64, i64, i64, i64) -> i64 apple_aarch64 {
    sig0 = (i64, i64, i64) -> i8 apple_aarch64
    fn0 = %is_equal sig0
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = load.i64 notrap readonly can_move v0+32
    v11 = icmp ult v2, v10
    brif v11, block1, block9
block1:
    v12 = load.i64 notrap readonly can_move v0+40
    v13 = icmp ult v3, v12
    brif v13, block2, block9
block2:
    v14 = load.i64 notrap readonly can_move v0+48
    v15 = iadd v1, v2
    v16 = icmp ult v14, v15
    brif v16, block3, block9
block3:
    v17 = load.i64 notrap readonly can_move v0+56
    v18 = iadd v1, v17
    v19 = icmp ult v18, v2
    brif v19, block4, block9
block4:
    v20 = load.i32 notrap readonly can_move v0+96
    v21 = load.i32 notrap readonly can_move v0+100
    v22 = iadd v1, v2
    v23 = isub v22, v3
    v24 = iconst.i32 0
    jump block5(v24, v1)
block5(v30: i32, v31: i64):
    v32 = icmp eq v20, v30
    brif v32, block10, block6
block10 cold:
    v44 = call fn0(v31, v1, v3)
    brif v44, block8(v31), block6
block6:
    v33 = icmp uge v31, v23
    brif v33, block9, block7
block7:
    v34 = uload8.i32 notrap v31
    v35 = iadd v31, v3
    v36 = uload8.i32 notrap v35
    v37 = imul v21, v34
    v38 = isub v30, v37
    v42 = iconst.i32 1
    v39 = ishl v38, v42
    v40 = iadd v39, v36
    v43 = iconst.i64 1
    v41 = iadd v31, v43
    jump block5(v40, v41)
block8(v50: i64):
    return v50
block9:
    v51 = iconst.i64 0
    return v51
}
";

/// A VCode block label (`block8: ; block4`); instructions are indented.
fn is_label(l: &str) -> bool {
    l.starts_with("block") && l.contains(':')
}

/// The loop body: the block holding the hash update (`msub`), up to the
/// next block label.
fn body(code: &str) -> String {
    let mut out = String::new();
    let mut cur = String::new();
    for l in code.lines() {
        if is_label(l) {
            if cur.contains("msub") {
                out = cur.clone();
            }
            cur.clear();
        }
        cur.push_str(l);
        cur.push('\n');
    }
    if cur.contains("msub") {
        out = cur;
    }
    out
}

#[test]
fn hoisted_load_and_end_pointer_stay_out_of_the_loop() {
    let code = asm(ROLL);
    if std::env::var_os("SHOW").is_some() {
        eprintln!("{code}");
    }
    let b = body(&code);
    assert!(!b.is_empty(), "no hash update block:\n{code}");
    assert!(!b.contains("#100") && !b.contains("#0x64"), "factor reloaded in the loop:\n{b}\n--\n{code}");
    // The end compare's block must not rebuild `v1 + v2 - v3`.
    let lines: Vec<&str> = code.lines().collect();
    let cmp_block_subs = lines
        .split(|l| is_label(l))
        .filter(|blk| blk.iter().any(|l| l.contains("b.hs")))
        .filter(|blk| blk.iter().any(|l| l.trim_start().starts_with("sub x")))
        .count();
    assert_eq!(cmp_block_subs, 0, "end pointer rebuilt next to the end test:\n{code}");
}
