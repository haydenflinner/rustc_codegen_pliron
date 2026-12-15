//! `iconst128`: `iconst.i128` is valid IR per the builder but has no
//! isel rule on any target (and the reader rejects it — so this must be
//! built programmatically). The step rewrites it to an `iconcat` pair
//! of sign-extended i64 limbs.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, Signature, UserFuncName, types};
use cranelift_codegen::isa::CallConv;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

#[test]
fn iconst128_lowers_to_iconcat() {
    // -5 → lo=-5, hi=-1; 5 → lo=5, hi=0; MIN keeps its own pattern.
    for k in [-5i64, 5, 0, i64::MIN] {
        let mut f = Function::with_name_signature(
            UserFuncName::user(0, 0),
            Signature::new(CallConv::SystemV),
        );
        f.signature.returns.push(AbiParam::new(types::I128));
        let b = f.dfg.make_block();
        f.layout.append_block(b);
        let mut pos = FuncCursor::new(&mut f).at_bottom(b);
        let k128 = pos.ins().iconst(types::I128, k);
        pos.ins().return_(&[k128]);
        let before = f.clone();
        let n = pliron_clif_opt::clifpeep::iconst128(&mut f, true, false, true);
        assert_eq!(n, 1, "k={k}");
        let text = f.display().to_string();
        assert!(!text.contains("iconst.i128"), "k={k}:\n{text}");
        assert!(text.contains("iconcat"), "k={k}:\n{text}");
        // The i128 value is unchanged.
        check(&before, &f, &Facts::default(), &Config::default()).unwrap();
    }
}

#[test]
fn iconst128_i128_gate() {
    // `i128=false` (the pipeline's `has_i128` scan came up empty):
    // `iconst128_sweep` is skipped but `post_sweep` still runs — the
    // step is not gated as a whole, only the legality part.
    let mut f = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(CallConv::SystemV),
    );
    let b = f.dfg.make_block();
    f.layout.append_block(b);
    let p = f.dfg.append_block_param(b, types::I64);
    let mut pos = FuncCursor::new(&mut f).at_bottom(b);
    let zero = pos.ins().iconst(types::I64, 0);
    let sum = pos.ins().iadd(p, zero);
    pos.ins().return_(&[sum]);
    let n = pliron_clif_opt::clifpeep::iconst128(&mut f, true, false, false);
    // post_sweep folds `p + 0` to `p` even with the sweep skipped.
    assert!(n > 0, "post_sweep should still run:\n{}", f.display());
    let text = f.display().to_string();
    assert!(!text.contains("iadd"), "folded:\n{text}");

    // And an `iconst.i128` left in place by a caller that (wrongly)
    // passed i128=false stays — the gate is a contract, not a scan.
    let mut g = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(CallConv::SystemV),
    );
    let gb = g.dfg.make_block();
    g.layout.append_block(gb);
    let mut pos = FuncCursor::new(&mut g).at_bottom(gb);
    let k128 = pos.ins().iconst(types::I128, 7);
    pos.ins().return_(&[k128]);
    let n = pliron_clif_opt::clifpeep::iconst128(&mut g, true, false, false);
    assert_eq!(n, 0, "sweep skipped, iconst.i128 survives:\n{}", g.display());
}
