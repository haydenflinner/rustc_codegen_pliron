//! `PLIRON_INDUCT2_SHARED_X64` (default on): the shared-index rule of
//! `indvars_shared.rs` with no knob set, on x86-64 only. Its own test binary,
//! so no other test sets `PLIRON_INDUCT2_SHARED`.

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

fn run(target: &pliron_clif_opt::target::Target) -> Function {
    assert!(std::env::var_os("PLIRON_INDUCT2_SHARED").is_none());
    assert!(std::env::var_os("PLIRON_INDUCT2_SHARED_X64").is_none());
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut derived = pliron_clif_opt::vmap::VMap::default();
    pliron_clif_opt::indvars::run(&mut f, &mut Analysis::default(), target, &mut derived);
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(&f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    f
}

#[test]
fn shared_index_is_the_x64_default_only() {
    let f = run(&pliron_clif_opt::target::Target::x86_64());
    assert!(a_indexed_in_loop(&f), "x86-64: `a + i*8` became a stepped pointer:\n{}", f.display());
    let f = run(&pliron_clif_opt::target::Target::aarch64());
    assert!(!a_indexed_in_loop(&f), "aarch64: `a + i*8` stayed indexed:\n{}", f.display());
}
