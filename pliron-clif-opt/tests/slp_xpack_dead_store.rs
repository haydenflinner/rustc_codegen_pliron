//! xpack must not treat a later store through a different unresolved base as
//! certainly overwriting an earlier lane-result store. `may_overlap` is only
//! a may-alias verdict for two `Root::V` footprints; byte containment is a
//! kill proof only when both footprints are known to be in the same object.
//! The burn recip autodiff kernel lost its forward-output store this way
//! (2026-11-29): the backward store went to a different tensor, but both
//! dynamic addresses normalized to `(unresolved root, off 0, size 4)`.

use cranelift_codegen::data_value::DataValue;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;

// ss0 and ss1 are distinct at runtime, but the dynamic `iadd` addresses do
// not peel to stack-slot roots. xpack pairs the two `fdiv`s; the first
// lane's store sits before the vector emit point and must sink, not die as
// "overwritten" by the later store through the other base.
const SRC: &str = "function %t(i64) -> f32 {
    ss0 = explicit_slot 8, align = 8
    ss1 = explicit_slot 8, align = 8
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = stack_addr.i64 ss1
    v3 = iadd v1, v0
    v4 = iadd v2, v0
    v30 = f32const 0x1.000000p1
    store notrap v30, v3
    v5 = load.f32 notrap v3
    v20 = f32const 0x1.000000p0
    v6 = fdiv.f32 v20, v5
    store notrap v6, v4
    v7 = fmul v5, v5
    v8 = fdiv.f32 v20, v7
    store notrap v8, v3
    v10 = load.f32 notrap v4
    return v10
}";

fn eval(f: &Function) -> f32 {
    let mut fs = FunctionStore::default();
    fs.add(f.name.to_string(), f);
    let mut it = Interpreter::new(InterpreterState::default().with_function_store(fs));
    match it
        .call_by_name(&f.name.to_string(), &[DataValue::I64(0)])
        .unwrap()
    {
        ControlFlow::Return(r) => match r[0] {
            DataValue::F32(x) => x.as_f32(),
            ref o => panic!("{o:?}"),
        },
        _ => panic!("no return"),
    }
}

#[test]
fn xpack_does_not_delete_live_lane_store() {
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    assert_eq!(eval(&f), 0.5);
    let n = pliron_clif_opt::slp::run(
        &mut f,
        &mut Analysis::default(),
        &FxHashSet::default(),
        true,
        false,
    );
    assert!(
        n > 0,
        "xpack did nothing; the test no longer covers it:\n{}",
        f.display()
    );
    let stores = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Store)
        .count();
    assert_eq!(
        stores,
        3,
        "xpack dropped or merged a scalar store:\n{}",
        f.display()
    );
    assert_eq!(
        eval(&f),
        0.5,
        "xpack lost the lane-0 store:\n{}",
        f.display()
    );
}
