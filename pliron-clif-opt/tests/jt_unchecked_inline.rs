//! Regression test for the unchecked dead-default inline jump-table form.
//!
//! `jt_huge_default` covers checked inline tables. The unchecked form emits
//! no clamp, so its copy of `ridx` into `rtmp2` is the only write of the
//! register used by the inline table load. Force the inline form with
//! `PLIRON_JT_NARROW=0` and check the exact emission boundary: the `mov`
//! must be the instruction immediately before the dispatch's `adr`.

#![cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;

use cranelift_codegen::ir::{
    AbiParam, BlockCall, Function, InstBuilder, JumpTableData, Signature, TrapCode, UserFuncName,
    types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use jtcommon::{Code, compile_func, has_inline_dispatch};

fn unchecked_function() -> Function {
    let mut sig = Signature::new(CallConv::triple_default(&target_lexicon::Triple::host()));
    sig.params.push(AbiParam::new(types::I32));
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut fb = FunctionBuilder::new(&mut func, &mut builder_ctx);
    let entry = fb.create_block();
    let default = fb.create_block();
    let targets: Vec<_> = (0..4).map(|_| fb.create_block()).collect();
    fb.append_block_param(entry, types::I32);

    fb.switch_to_block(entry);
    let index = fb.block_params(entry)[0];
    let (dbc, target_calls) = {
        let pool = &mut fb.func.dfg.value_lists;
        (
            BlockCall::new(default, std::iter::empty(), pool),
            targets
                .iter()
                .map(|&b| BlockCall::new(b, std::iter::empty(), pool))
                .collect::<Vec<_>>(),
        )
    };
    let jt = fb
        .func
        .create_jump_table(JumpTableData::new(dbc, &target_calls));
    fb.ins().br_table(index, jt);

    fb.switch_to_block(default);
    fb.ins().trap(TrapCode::unwrap_user(2));
    for (k, &target) in targets.iter().enumerate() {
        fb.switch_to_block(target);
        let v = fb.ins().iconst(types::I64, k as i64);
        fb.ins().return_(&[v]);
    }
    fb.seal_all_blocks();
    drop(fb);
    func
}

fn word(code: &Code, off: usize) -> u32 {
    code.word(off)
}

fn adr_target(w: u32, off: usize) -> Option<usize> {
    if w & 0x9f00_0000 != 0x1000_0000 {
        return None;
    }
    let imm = (((w >> 5) & 0x7ffff) << 2) | ((w >> 29) & 3);
    let imm = ((imm << 11) as i32) >> 11;
    Some((off as i64 + imm as i64) as usize)
}

fn is_br(w: u32) -> bool {
    w & 0xffff_fc1f == 0xd61f_0000
}

/// Find the stock inline dispatch `adr; ldrsw [.., uxtw #2]; add; br`.
fn inline_dispatch(code: &Code) -> Option<(usize, u32)> {
    (3..code.bytes.len() / 4).find_map(|i| {
        let br = 4 * i;
        let load = word(code, br - 8);
        if !is_br(word(code, br)) || load >> 22 != 0b1011100010 {
            return None;
        }
        let adr = br - 12;
        adr_target(word(code, adr), adr)?;
        Some((adr, load))
    })
}

/// Decode the architectural register-move alias `mov wd, wm`
/// (`orr wd, wzr, wm`), returning `(rm, rd)`.
fn decode_mov32(w: u32) -> Option<(u32, u32)> {
    // Keep every fixed bit plus the zero shift amount and the `wzr` rn field;
    // mask out only rm (bits 20..16) and rd (bits 4..0).
    let variable = (0x1f << 16) | 0x1f;
    ((w & !variable) == 0x2a00_03e0).then_some(((w >> 16) & 31, w & 31))
}

// r[verify clif.vendor.jt]
#[test]
fn unchecked_inline_table_copies_index_into_table_temp() {
    // Both knobs are read once per process; this integration test is its own
    // test binary, so setting them here determines the lowering and emission.
    unsafe {
        std::env::set_var("PLIRON_SWITCH_KEEPDEAD", "1");
        std::env::set_var("PLIRON_JT_NARROW", "0");
    }

    let code = compile_func(unchecked_function());
    assert!(has_inline_dispatch(&code), "test did not force the inline dispatch");
    let (adr, load) = inline_dispatch(&code).expect("no inline jump-table dispatch");

    // In this sequence the load both writes `rtmp2` and indexes with it:
    // `ldrsw xtmp2, [xtmp1, wtmp2, uxtw #2]`.
    let load_rd = load & 31;
    let load_index = (load >> 16) & 31;
    assert_eq!(
        load_rd, load_index,
        "inline load does not use rtmp2 as both destination and index: {load:#010x}"
    );

    // This is the regression assertion. Emission of the atomic JTSequence
    // starts with the unchecked copy and then emits the `adr`, so the copy is
    // exactly adjacent. Without it nothing writes the load's index register.
    let before = adr
        .checked_sub(4)
        .map(|off| word(&code, off));
    let Some((_rm, rd)) = before.and_then(decode_mov32) else {
        panic!("missing mov into the inline table index before adr at {adr:#x}: preceding word {before:#010x?}");
    };
    assert_eq!(
        rd, load_index,
        "adjacent mov writes w{rd}, but the inline table indexes with w{load_index}"
    );
}
