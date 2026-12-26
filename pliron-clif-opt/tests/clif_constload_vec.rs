//! `PLIRON_CLIF_CONSTLOAD_VEC`: non-volatile, non-trapping 128-bit vector
//! loads (`load.i8x16`, `load.i64x2`, etc.) from immutable relocation-free
//! constant globals in `Pipe::const_tables` fold into `vconst`.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::memcmpk::{Tables, fold_const_loads};
use std::sync::Arc;

const VEC_RODATA: &str = "function %f() -> i64 {
    gv0 = symbol colocated u1:7
block0:
    v0 = symbol_value.i64 gv0
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = bitcast.i64x2 little v1
    v4 = bitcast.i64x2 little v2
    v5 = extractlane v3, 0
    v6 = extractlane v4, 1
    v7 = iadd v5, v6
    return v7
}";

#[test]
fn clif_constload_folds_128bit_vector_loads_to_vconst() {
    if std::env::var_os("PLIRON_CLIF_CONSTLOAD_VEC").is_none() {
        // SAFETY: passing `PLIRON_CLIF_CONSTLOAD_VEC=0` overrides this to
        // verify the test fails without the transform.
        unsafe { std::env::set_var("PLIRON_CLIF_CONSTLOAD_VEC", "1"); }
    }
    let mut tables = Tables::default();
    let mut bytes = [0u8; 32];
    bytes[0] = 0x01;
    bytes[1] = 0x02;
    bytes[24] = 0x10;
    bytes[25] = 0x20;
    tables.insert(7, Arc::from(&bytes[..]));

    let mut f: Function = cranelift_reader::parse_functions(VEC_RODATA).unwrap().remove(0);
    let folded = fold_const_loads(&mut f, &tables, true);
    assert_eq!(folded, 2, "expected both load.i8x16 to fold to vconst:\n{}", f.display());

    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verifier::verify_function(&f, &flags).expect("valid CLIF after vector fold_const_loads");

    let mut vconsts = 0usize;
    let mut loads = 0usize;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            match f.dfg.insts[i].opcode() {
                Opcode::Vconst => vconsts += 1,
                Opcode::Load => loads += 1,
                _ => {}
            }
        }
    }
    assert_eq!(vconsts, 2, "expected 2 vconst insts:\n{}", f.display());
    assert_eq!(loads, 0, "expected 0 load insts:\n{}", f.display());

    // Check exact constant bytes match the table slices.
    let mut found: Vec<Vec<u8>> = Vec::new();
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if let cranelift_codegen::ir::InstructionData::UnaryConst {
                opcode: Opcode::Vconst,
                constant_handle,
            } = f.dfg.insts[i]
            {
                found.push(f.dfg.constants.get(constant_handle).as_slice().to_vec());
            }
        }
    }
    assert_eq!(found[0], &bytes[0..16]);
    assert_eq!(found[1], &bytes[16..32]);
}
