//! Regression test for wasmtime#14826 / GHSA-mghf-wjfp-p5xm.
//!
//! On aarch64 the old checked `JTSequence` branched to its default target
//! with `b.hs` (a +/-1MiB `Branch19`) and then atomically emitted the inline
//! jump table. With more than 1MiB of table data there is no island inside
//! the sequence where a veneer can be placed, so release-mode patching could
//! truncate the displacement and jump to a wrong target. The fixed sequence
//! must not contain that conditional branch at all: it clamps out-of-range
//! indices to a final table entry holding the default target.
//!
//! This test forces the inline form (`PLIRON_JT_NARROW=0`) because the
//! deferred-table form does not put table bytes inside the dispatch. The
//! static no-`b.hs` assertion is what fails cleanly on the unfixed code; the
//! execution below then proves the fixed machine code for both in-range and
//! out-of-range indices.

#![cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;
use cranelift_codegen::ir::{AbiParam, BlockCall, Function, InstBuilder, JumpTableData, Signature, UserFuncName, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use jtcommon::{Code, compile_func, has_inline_dispatch};

/// One more than enough 4-byte entries to span 1MiB, plus margin so the
/// unfixed default branch is unambiguously outside its signed range.
const N: usize = 262_400;

/// A table with `N` non-default entries, all branching to the same arm.
/// Repeating one target keeps the CFG small while still making the emitted
/// inline table itself larger than 1MiB. Build it programmatically: parsing
/// a quarter-million-entry textual table costs much more test time than the
/// actual compile.
fn huge_function() -> Function {
    let mut sig = Signature::new(CallConv::triple_default(&target_lexicon::Triple::host()));
    sig.params.push(AbiParam::new(types::I32));
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut fb = FunctionBuilder::new(&mut func, &mut builder_ctx);
    let entry = fb.create_block();
    let default = fb.create_block();
    let target = fb.create_block();
    fb.append_block_param(entry, types::I32);

    fb.switch_to_block(entry);
    let index = fb.block_params(entry)[0];
    let (dbc, target_call) = {
        let pool = &mut fb.func.dfg.value_lists;
        (
            BlockCall::new(default, std::iter::empty(), pool),
            BlockCall::new(target, std::iter::empty(), pool),
        )
    };
    let entries = vec![target_call; N];
    let jt = fb.func.create_jump_table(JumpTableData::new(dbc, &entries));
    fb.ins().br_table(index, jt);

    fb.switch_to_block(default);
    let zero = fb.ins().iconst(types::I64, 0);
    fb.ins().return_(&[zero]);
    fb.switch_to_block(target);
    let five = fb.ins().iconst(types::I64, 5);
    fb.ins().return_(&[five]);
    fb.seal_all_blocks();
    drop(fb);
    func
}

fn word(code: &Code, off: usize) -> u32 {
    code.word(off)
}

/// True when `w` is `b.hs` (the conditional default branch used by the
/// vulnerable sequence). The architectural low bit at bit 4 is zero and the
/// HS condition code is 2, so the low five bits are exactly 2.
fn is_b_hs(w: u32) -> bool {
    w & 0xff00_001f == 0x5400_0002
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

/// Find the inline dispatch's `adr` (the first instruction of its fixed
/// PC-relative part) and the table address it materializes.
fn inline_dispatch(code: &Code) -> Option<(usize, usize)> {
    (3..code.bytes.len() / 4).find_map(|i| {
        let br = 4 * i;
        if !is_br(word(code, br)) || word(code, br - 8) >> 22 != 0b1011100010 {
            return None;
        }
        let adr = br - 12;
        Some((adr, adr_target(word(code, adr), adr)?))
    })
}

// r[verify clif.vendor.jt]
#[test]
fn huge_inline_table_default_uses_final_entry_not_bhs() {
    // Must be set before the vendored emitter reads its once-per-process knob.
    unsafe { std::env::set_var("PLIRON_JT_NARROW", "0") };

    let code = compile_func(huge_function());
    assert!(has_inline_dispatch(&code), "test did not force the inline dispatch");
    let (adr, table) = inline_dispatch(&code).expect("no inline jump-table dispatch");
    assert_eq!(table, adr + 16, "inline table does not directly follow the dispatch");
    assert!(table + 4 * N <= code.bytes.len());

    // This is the regression assertion: the vulnerable sequence has `b.hs`
    // immediately in front of the PC-relative dispatch. Scan backward far
    // enough to cover the compare and the multi-instruction constant
    // materialization used for this large table size. The fixed sequence has
    // no conditional default branch at all.
    let first = adr / 4;
    for i in first.saturating_sub(16)..=first {
        assert!(
            !is_b_hs(word(&code, 4 * i)),
            "vulnerable b.hs default branch remains at word {i} (offset {:#x})",
            4 * i
        );
    }

    // The fixed inline table has N target entries plus the final default
    // entry. Entries are signed byte offsets relative to the table start.
    // All repeated in-range entries must agree; the default entry must differ
    // (its block is distinct). Execution then checks the clamp for indices
    // around the unsigned boundary values.
    let entry = |k: usize| i32::from_le_bytes(code.bytes[table + 4 * k..table + 4 * k + 4].try_into().unwrap());
    assert_eq!(entry(0), entry(N - 1), "repeated in-range entries differ");
    assert_ne!(entry(N - 1), entry(N), "default is not a distinct final table entry");

    let f: extern "C" fn(i32) -> i64 = unsafe { std::mem::transmute(code.entry()) };
    for index in [0, 1, 5, (N - 1) as i32] {
        assert_eq!(f(index), 5, "in-range index {index}");
    }
    for index in [
        N as i32,
        (N + 1) as i32,
        (N + 37_600) as i32,
        i32::MAX,
        -1,
        i32::MIN,
    ] {
        assert_eq!(f(index), 0, "out-of-range index {index}");
    }
}
