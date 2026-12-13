//! Wave-3 x64 regression tests: indirect sibling calls and the hot NFA
//! jump-table shape.

use cranelift_codegen::ir::{AbiParam, Function, InstructionData, Opcode, Signature, types};
use cranelift_codegen::isa::CallConv;
use pliron_cfg::target::Target;
use pliron_clif_opt::sibcall;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn opcount(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

#[test]
fn x64_indirect_call_before_return_becomes_tail_call() {
    let mut f = parse(
        "function %f(i64) -> i64 system_v {\n    sig0 = (i64) -> i64 system_v\nblock0(v0: i64):\n    v1 = call_indirect sig0, v0(v0)\n    return v1\n}\n",
    );
    assert_eq!(sibcall::run(&mut f, &Default::default(), Target::x86_64()), 1, "{}", f.display());
    assert_eq!(opcount(&f, Opcode::ReturnCallIndirect), 1, "{}", f.display());
    assert_eq!(opcount(&f, Opcode::CallIndirect), 0, "{}", f.display());
    assert_eq!(opcount(&f, Opcode::Return), 0, "{}", f.display());
}

#[test]
fn x64_register_limits_are_sysv_not_aarch64() {
    let mut s = Signature::new(CallConv::SystemV);
    for _ in 0..6 {
        s.params.push(AbiParam::new(types::I64));
    }
    assert!(sibcall::reg_only(&s, Target::x86_64()));
    s.params.push(AbiParam::new(types::I64));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));
    assert!(sibcall::reg_only(&s, Target::aarch64()));

    // An x64 SysV i128 occupies a pair of integer argument registers.
    let mut s = Signature::new(CallConv::SystemV);
    for _ in 0..5 {
        s.params.push(AbiParam::new(types::I64));
    }
    s.params.push(AbiParam::new(types::I128));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));
}

#[test]
fn windows_fastcall_register_only_indirect_becomes_tail_call() {
    // The uniform 32-byte shadow space means a register-only fastcall
    // tail call needs no stack rewriting: the callee inherits exactly
    // the frame layout it expects. This is tiny-skia's lowp `StageFn`
    // shape on Win64, which LLVM already emits as `jmpq *%rdx`.
    let mut f = parse(
        "function %f(i64) -> i64 windows_fastcall {\n    sig0 = (i64) -> i64 windows_fastcall\nblock0(v0: i64):\n    v1 = call_indirect sig0, v0(v0)\n    return v1\n}\n",
    );
    assert_eq!(sibcall::run(&mut f, &Default::default(), Target::x86_64()), 1, "{}", f.display());
    assert_eq!(opcount(&f, Opcode::ReturnCallIndirect), 1, "{}", f.display());
}

#[test]
fn windows_fastcall_positional_lane_model() {
    // Positions are shared between the integer and float lanes:
    // `fn(i64, i64, i64, i64, f64)` is five positions even though each
    // class fits in four lanes of its own — the float lands on the
    // stack and the signature must be rejected.
    let mut s = Signature::new(CallConv::WindowsFastcall);
    for _ in 0..4 {
        s.params.push(AbiParam::new(types::I64));
    }
    assert!(sibcall::reg_only(&s, Target::x86_64()));
    s.params.push(AbiParam::new(types::F64));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));

    // Two ints and two floats are four positions: accepted.
    let mut s = Signature::new(CallConv::WindowsFastcall);
    s.params.push(AbiParam::new(types::I32));
    s.params.push(AbiParam::new(types::F32));
    s.params.push(AbiParam::new(types::I64));
    s.params.push(AbiParam::new(types::F64));
    assert!(sibcall::reg_only(&s, Target::x86_64()));

    // 128-bit vectors are passed indirectly under fastcall — a pointer
    // into the dying frame — and i128's lane pairing is positional; both
    // are rejected outright.
    let mut s = Signature::new(CallConv::WindowsFastcall);
    s.params.push(AbiParam::new(types::I8X16));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));
    let mut s = Signature::new(CallConv::WindowsFastcall);
    s.params.push(AbiParam::new(types::I128));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));

    // Multi-value returns are left to the `tail` convention for now.
    let mut s = Signature::new(CallConv::WindowsFastcall);
    s.params.push(AbiParam::new(types::I64));
    s.returns.push(AbiParam::new(types::I64));
    assert!(sibcall::reg_only(&s, Target::x86_64()));
    s.returns.push(AbiParam::new(types::I64));
    assert!(!sibcall::reg_only(&s, Target::x86_64()));
}

#[test]
fn nfa_shaped_six_cluster_table_survives_brchain() {
    // regex-automata's PikeVM epsilon dispatch: nine dense tags in six
    // maximal same-target runs. This must stay an indirect jump table on
    // x64; flattening it into a compare chain was the hot-loop regression.
    let mut f = parse(
        "function %f(i32, i64) -> i64 {\nblock0(v0: i32, v1: i64):\n    br_table v0, block10, [block1, block1, block1, block2, block3, block4, block5, block1, block1]\nblock1:\n    return v1\nblock2:\n    v2 = iconst.i64 2\n    v3 = iadd v1, v2\n    return v3\nblock3:\n    v4 = iconst.i64 3\n    v5 = iadd v1, v4\n    return v5\nblock4:\n    v6 = iconst.i64 4\n    v7 = iadd v1, v6\n    return v7\nblock5:\n    v8 = iconst.i64 5\n    v9 = iadd v1, v8\n    return v9\nblock10 cold:\n    trap user2\n}\n",
    );
    assert_eq!(pliron_clif_opt::brchain::run_with(&mut f, None, true, true), 0, "{}", f.display());
    assert_eq!(opcount(&f, Opcode::BrTable), 1, "{}", f.display());
    let has_branch_table = f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).any(|i| {
        matches!(f.dfg.insts[i], InstructionData::BranchTable { .. })
    });
    assert!(has_branch_table, "{}", f.display());
}
