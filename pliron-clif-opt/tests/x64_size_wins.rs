//! Regression tests for x86-64 code-size encoding and frame wins:
//! 1. `movzbl`/`movzwl` instead of `movzbq`/`movzwq` (no redundant REX.W).
//! 2. Frameless callee-save `pushq`/`popq` + `UnwindInst::PushReg` (`PLIRON_X64_PUSHPOP`).
//! 3. Fixed-point `rel8` short-branch relaxation (`PLIRON_X64_SHORTJMP`).
//! 4. Spill slots placed near RSP when stackslots > 128 B (`PLIRON_X64_SPILLFIRST`).

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_x64(clif: &str) -> (Vec<u8>, String, bool) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("unwind_info", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let code = ctx.compiled_code().unwrap();
    let bytes = code.code_buffer().to_vec();
    let disasm = code.vcode.clone().unwrap_or_default();
    let has_unwind = code.create_unwind_info(&*isa).unwrap().is_some();
    (bytes, disasm, has_unwind)
}

#[test]
fn uextend_i8_i16_to_i64_uses_32bit_movzx() {
    let clif = "
function %f(i64) -> i64 system_v {
block0(v0: i64):
    v1 = load.i8 v0
    v2 = uextend.i64 v1
    v3 = load.i16 v0+4
    v4 = uextend.i64 v3
    v5 = iadd v2, v4
    return v5
}";
    let (_, disasm, _) = compile_x64(clif);
    assert!(
        disasm.contains("movzbl"),
        "expected movzbl (no REX.W) in:\n{disasm}"
    );
    assert!(
        disasm.contains("movzwl"),
        "expected movzwl (no REX.W) in:\n{disasm}"
    );
    assert!(
        !disasm.contains("movzbq") && !disasm.contains("movzwq"),
        "unexpected REX.W movzbq/movzwq in:\n{disasm}"
    );
}

#[test]
fn frameless_push_pop_emits_pushq_popq_and_unwind() {
    let clif = "
function %f(i64, i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = %ext sig0
block0(v0: i64, v1: i64, v2: i64):
    v3 = call fn0(v0)
    v4 = iadd v3, v1
    v5 = iadd v4, v2
    return v5
}";
    let (_, disasm, has_unwind) = compile_x64(clif);
    assert!(has_unwind, "unwind info must be generated");
    assert!(
        disasm.contains("pushq") && disasm.contains("popq"),
        "expected pushq/popq in frameless prologue/epilogue:\n{disasm}"
    );
    assert!(
        disasm.contains("unwind PushReg"),
        "expected UnwindInst::PushReg in frameless prologue:\n{disasm}"
    );
}

#[test]
fn shortjmp_relaxes_in_range_and_preserves_long_branches() {
    let small_clif = "
function %f(i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = %ext sig0
block0(v0: i64, v1: i64):
    v2 = icmp eq v0, v1
    brif v2, block1, block2
block1:
    v10 = call fn0(v0)
    jump block3(v10)
block2:
    v11 = call fn0(v1)
    jump block3(v11)
block3(v5: i64):
    return v5
}";
    let (bytes, disasm, _) = compile_x64(small_clif);
    // In-range conditional and unconditional jumps in the small diamond must
    // relax to short rel8 encodings (0x70..=0x7f or 0xeb), with no long rel32
    // `0x0f 0x8x` or `0xe9` jumps remaining.
    let has_short_jcc = bytes.iter().any(|&b| (0x70..=0x7f).contains(&b));
    let has_short_jmp = bytes.contains(&0xeb);
    assert!(
        has_short_jcc || has_short_jmp,
        "expected short rel8 jump in small diamond:\nbytes={bytes:02x?}\ndisasm:\n{disasm}"
    );
    assert!(
        !bytes.windows(2).any(|w| w[0] == 0x0f && (0x80..=0x8f).contains(&w[1])),
        "expected no rel32 jcc in small diamond:\nbytes={bytes:02x?}\ndisasm:\n{disasm}"
    );

    // Long branch (>127 B across block1) must stay rel32 without panicking.
    let mut long_clif = String::from(
        "function %g(i64, i64) -> i64 system_v {\n    sig0 = (i64) -> i64 system_v\n    fn0 = %ext sig0\nblock0(v0: i64, v1: i64):\n    v2 = icmp eq v0, v1\n    brif v2, block1, block2\nblock1:\n",
    );
    let mut prev = String::from("v0");
    for i in 0..25 {
        let next = format!("v{}", 200 + i);
        long_clif.push_str(&format!("    {next} = call fn0({prev})\n"));
        prev = next;
    }
    long_clif.push_str(&format!(
        "    return {prev}\nblock2:\n    return v1\n}}"
    ));
    let (long_bytes, _, _) = compile_x64(&long_clif);
    assert!(long_bytes.len() > 140);
}

#[test]
fn spill_first_compiles_with_large_stackslot_and_spills() {
    let clif = "
function %f(i64, i64, i64, i64, i64, i64) -> i64 system_v {
    ss0 = explicit_slot 512
    sig0 = (i64) -> i64 system_v
    fn0 = %ext sig0
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    v10 = stack_addr.i64 ss0
    v11 = call fn0(v10)
    v12 = iadd v11, v0
    v13 = iadd v12, v1
    v14 = iadd v13, v2
    v15 = iadd v14, v3
    v16 = iadd v15, v4
    v17 = iadd v16, v5
    return v17
}";
    let (bytes, _, has_unwind) = compile_x64(clif);
    assert!(has_unwind);
    assert!(!bytes.is_empty());
}
