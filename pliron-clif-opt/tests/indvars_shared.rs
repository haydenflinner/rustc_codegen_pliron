//! `PLIRON_INDUCT2_SHARED=1`: on a target with scaled addressing, a
//! `base + i*8` address is not turned into a stepped pointer when another
//! array indexed by the same `i` keeps its `(base2, i, 8)` form. The loop
//! keeps an index register for that one anyway. num-bigint's `montgomery`
//! limb loop got a pointer for `a[i]` next to `b[i]`'s index, and `ivrefold`
//! later rebased the pointer on the index (`a` back in the loop), leaving
//! `a + off + 8 <u end`: two `lea`s a trip on x86-64.

use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::pipeline::Analysis;

/// `for i in 0..n { b[i] += a[i] + carry }`, with `a` read again after the
/// loop and the last `a + i*8` carried out in a header param.
const SRC: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3, v0, v3)

block1(v10: i64, v11: i64, v12: i64):
    v13 = iconst.i64 8
    v14 = imul v10, v13
    v15 = iadd v1, v14
    v16 = imul v10, v13
    v17 = iadd v0, v16
    v18 = icmp ult v10, v2
    brif v18, block2, block3

block2:
    v20 = load.i64 notrap v17
    v21 = load.i64 notrap v15
    v22 = iadd v20, v21
    v23 = iadd v22, v12
    store notrap v23, v15
    v24 = iconst.i64 1
    v25 = iadd v10, v24
    jump block1(v25, v17, v23)

block3:
    v30 = load.i64 notrap v0
    v31 = load.i64 notrap v11
    v32 = iadd v30, v31
    v33 = iadd v32, v12
    return v33
}";

/// Is `a` (`v0`) still an operand of an add inside the loop?
fn a_indexed_in_loop(f: &Function) -> bool {
    let v0 = f.dfg.block_params(f.layout.entry_block().unwrap())[0];
    f.layout.blocks().skip(1).take(2).any(|b| {
        f.layout.block_insts(b).any(|i| {
            matches!(f.dfg.insts[i], InstructionData::Binary { opcode: Opcode::Iadd, args }
                if args.iter().any(|&a| f.dfg.resolve_aliases(a) == v0))
        })
    })
}

#[test]
fn shared_index_keeps_the_second_array_indexed() {
    unsafe { std::env::set_var("PLIRON_INDUCT2_SHARED", "1") };
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut derived = pliron_clif_opt::vmap::VMap::default();
    pliron_clif_opt::indvars::run(&mut f, &mut Analysis::default(), &pliron_clif_opt::target::Target::host(), &mut derived);
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(&f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert!(a_indexed_in_loop(&f), "`a + i*8` became a stepped pointer:\n{}", f.display());
}
