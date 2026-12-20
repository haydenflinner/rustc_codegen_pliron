//! Regression tests for `PLIRON_VRP_LATCH_RANGE=1`.
//!
//! Verifies that inductive `[0, hi]` bounds on a multi-predecessor counting
//! loop parameter (`i = 0`, `i' = i + 1`, latch `i' < 4` -> header) allow
//! `vrp` to eliminate all `rustfft`-shaped bounds checks (`4*i < 16`,
//! `4*i - 1 < 15` when `i != 0`, `4*i + 1 < 15`, `4*i + 2 < 15`,
//! `4*i + 3 < 16`), while keeping checks that can actually fail (`4*i + 2 < 14`,
//! `4*i + 3 < 15`, or when `init = 4`).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, InstructionData, Opcode, Signature,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use pliron_clif_opt::pipeline::Analysis;
use target_lexicon::PointerWidth;

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn verify(func: &Function) {
    let flags = settings::Flags::new(settings::builder());
    verify_function(func, &flags).unwrap_or_else(|e| panic!("verify failed: {e}\n{func}"));
}

/// Build `for i in init..4 { checks(i) }` returning the number of checks passed.
fn build_loop(init: i64, checks: &[(i64, i64, bool)]) -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fbc);

    let entry = b.create_block();
    let hdr = b.create_block();
    let nz = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();
    b.append_block_param(hdr, types::I64); // i
    b.append_block_param(hdr, types::I64); // acc
    b.append_block_param(body, types::I64); // acc

    b.switch_to_block(entry);
    let i0 = b.ins().iconst(types::I64, init);
    let z = b.ins().iconst(types::I64, 0);
    b.ins().jump(hdr, &[i0.into(), z.into()]);

    b.switch_to_block(hdr);
    let i = b.block_params(hdr)[0];
    let acc0 = b.block_params(hdr)[1];
    let is_nz = b.ins().icmp_imm(IntCC::NotEqual, i, 0);
    b.ins().brif(is_nz, nz, &[], body, &[acc0.into()]);

    b.switch_to_block(nz);
    let mut acc_nz = acc0;
    for &(off, lim, only_nz) in checks {
        if only_nz {
            let s = b.ins().ishl_imm_s(i, 2);
            let k = b.ins().iconst(types::I64, off);
            let idx = b.ins().iadd(s, k);
            let l = b.ins().iconst(types::I64, lim);
            let ok = b.ins().icmp(IntCC::UnsignedLessThan, idx, l);
            let ok64 = b.ins().uextend(types::I64, ok);
            acc_nz = b.ins().iadd(acc_nz, ok64);
        }
    }
    b.ins().jump(body, &[acc_nz.into()]);

    b.switch_to_block(body);
    let mut acc = b.block_params(body)[0];
    for &(off, lim, only_nz) in checks {
        if !only_nz {
            let s = b.ins().ishl_imm_s(i, 2);
            let k = b.ins().iconst(types::I64, off);
            let idx = b.ins().iadd(s, k);
            let l = b.ins().iconst(types::I64, lim);
            let ok = b.ins().icmp(IntCC::UnsignedLessThan, idx, l);
            let ok64 = b.ins().uextend(types::I64, ok);
            acc = b.ins().iadd(acc, ok64);
        }
    }
    let one = b.ins().iconst(types::I64, 1);
    let next = b.ins().iadd(i, one);
    let four = b.ins().iconst(types::I64, 4);
    let cont = b.ins().icmp(IntCC::UnsignedLessThan, next, four);
    b.ins().brif(cont, hdr, &[next.into(), acc.into()], exit, &[]);

    b.switch_to_block(exit);
    b.ins().return_(&[acc]);
    b.seal_all_blocks();
    b.finalize(tcfg());
    func
}

fn count_ult(func: &Function) -> usize {
    let mut n = 0;
    for blk in func.layout.blocks() {
        for inst in func.layout.block_insts(blk) {
            if let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::UnsignedLessThan,
                ..
            } = func.dfg.insts[inst]
            {
                n += 1;
            }
        }
    }
    n
}

fn run_vrp(func: &mut Function) -> usize {
    let mut an = Analysis::default();
    let k = pliron_clif_opt::vrp::run(func, &mut an);
    verify(func);
    k
}

#[test]
fn vrp_latch_range_child() {
    if std::env::var_os("VRP_LATCH_SUB").is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("vrp_latch_range_child")
                .arg("--nocapture")
                .env("VRP_LATCH_SUB", "1")
                .env("PLIRON_VRP_LATCH_RANGE", mode)
                .status()
                .unwrap();
            assert!(st.success(), "mode={mode} failed");
        }
        return;
    }
    let on = std::env::var("PLIRON_VRP_LATCH_RANGE").as_deref() == Ok("1");

    // All 5 rustfft column_butterflies_and_transpose bounds checks.
    let mut f_ok = build_loop(
        0,
        &[
            (0, 16, false),
            (-1, 15, true),
            (1, 15, false),
            (2, 15, false),
            (3, 16, false),
        ],
    );
    let before = count_ult(&f_ok);
    assert_eq!(before, 6, "5 checks + 1 latch");
    let _k = run_vrp(&mut f_ok);
    let after = count_ult(&f_ok);
    if on {
        assert_eq!(after, 1, "expected all 5 checks folded (only latch left):\n{f_ok}");
    } else {
        assert_eq!(after, 6, "PLIRON_VRP_LATCH_RANGE=0 must keep all checks:\n{f_ok}");
    }

    // Negative: checks that can fail when i == 3 (4*3+2 = 14 !< 14, 4*3+3 = 15 !< 15).
    let mut f_tight = build_loop(0, &[(2, 14, false), (3, 15, false)]);
    run_vrp(&mut f_tight);
    assert_eq!(count_ult(&f_tight), 3, "tight checks must remain:\n{f_tight}");

    // Negative: init = 4 violates the [0, 3] induction base case.
    let mut f_bad_init = build_loop(4, &[(0, 16, false), (1, 15, false)]);
    run_vrp(&mut f_bad_init);
    assert_eq!(count_ult(&f_bad_init), 3, "init=4 must not fold:\n{f_bad_init}");
}
