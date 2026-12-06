// `PLIRON_CONSTINTER` must share only identical immutable constants: the
// type is part of the key, and distinct payloads still get distinct shells.

use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::Context;
use pliron_ir_opt::sroa::mk_const;
use pliron_ir_opt::state::{ConstVal, State};

// r[verify front.ir.consts]
#[test]
fn duplicate_constants_share_one_undef_shell() {
    unsafe { std::env::set_var("PLIRON_CONSTINTER", "1") };
    let ctx = &mut Context::new();
    let st = &mut State::default();
    let i32t = IntegerType::get(ctx, 32, Signedness::Signless).into();
    let i64t = IntegerType::get(ctx, 64, Signedness::Signless).into();

    let a = mk_const(ctx, st, i32t, ConstVal::Bits(1));
    let b = mk_const(ctx, st, i32t, ConstVal::Bits(1));
    assert_eq!(a, b);
    assert_eq!(st.consts.len(), 1);

    let z = mk_const(ctx, st, i32t, ConstVal::Zero);
    assert_ne!(a, z);
    let wide = mk_const(ctx, st, i64t, ConstVal::Bits(1));
    assert_ne!(a, wide);
    assert_eq!(st.consts.len(), 3);
    assert_eq!(ctx.ir_stats().0, 3);
}
