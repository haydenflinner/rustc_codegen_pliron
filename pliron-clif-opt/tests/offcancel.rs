//! `PLIRON_LOAD_OFFCANCEL=1`: cancel offsetting constant displacements in
//! indexed memory addresses (`load ((base - K) + idx) + K` -> `load (base + idx) + 0`)
//! on AArch64 so `[base, idx]` folds into one instruction with no `add`.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn parse(clif: &str) -> Function {
    cranelift_reader::parse_functions(clif).unwrap().remove(0)
}

#[test]
fn cancels_preheader_minus_one_with_plus_one_load_offset() {
    // Shape of `rayon::slice::sort::recurse`'s cyclic-permutation inner loop:
    // `b_l = offsets_l - 1`, `b_r = offsets_r - 1` in preheader;
    // in loop: `uload8 (b_l + i)+1`, `uload8 (b_r + i)`, `uload8 (b_r + i)+1`.
    let clif = "
function %cyclic(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 1
    v4 = isub v0, v3
    v5 = isub v1, v3
    v6 = iconst.i64 0
    jump block1(v3, v6)
block1(v10: i64, v11: i64):
    v12 = iadd v4, v10
    v13 = uload8.i64 notrap v12+1
    v14 = iadd v5, v10
    v15 = uload8.i64 notrap v14
    v16 = uload8.i64 notrap v14+1
    v17 = iadd v13, v15
    v18 = iadd v17, v16
    v19 = iadd v11, v18
    v20 = iadd v10, v3
    v21 = icmp ugt v2, v20
    brif v21, block1(v20, v19), block2(v19)
block2(v22: i64):
    return v22
}";
    let mut f = parse(clif);
    let on = std::env::var("PLIRON_LOAD_OFFCANCEL").as_deref() != Ok("0");
    if on {
        let n = pliron_clif_opt::offcancel::run(&mut f);
        assert_eq!(n, 2, "expected both +1 loads to cancel -1 preheader base");
    }

    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup("aarch64-unknown-linux-gnu".parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.clone().unwrap();

    let loop_asm: String = asm
        .lines()
        .skip_while(|l| !l.contains("; block1"))
        .take_while(|l| !l.contains("; block2"))
        .collect::<Vec<_>>()
        .join("\n");
    let ldrb_imm = loop_asm
        .lines()
        .filter(|l| l.contains("ldrb") && l.contains("#1]"))
        .count();
    assert_eq!(
        ldrb_imm, 0,
        "expected zero `ldrb [..., #1]` after offset cancellation:\n{loop_asm}"
    );
    let ldrb_reg = loop_asm
        .lines()
        .filter(|l| l.contains("ldrb") && l.contains(", x"))
        .count();
    assert_eq!(
        ldrb_reg, 3,
        "expected all 3 byte loads to use indexed `ldrb w, [base, idx]`:\n{loop_asm}"
    );
}

#[test]
fn skips_non_memory_use_or_non_canceling_offset() {
    let clif = "
function %skip(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = isub v0, v2
    v4 = iadd v3, v1
    v5 = uload8.i64 notrap v4+1
    v6 = iadd v5, v4
    return v6
}";
    let mut f = parse(clif);
    assert_eq!(
        pliron_clif_opt::offcancel::run(&mut f),
        0,
        "address with non-memory use must stay untouched"
    );
}
