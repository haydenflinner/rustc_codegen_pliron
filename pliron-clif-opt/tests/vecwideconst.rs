//! Wide-vector constants assembled through a stack slot must be recoverable
//! as one vector constant instead of scalar stores plus a wide reload.

use cranelift_codegen::ir::{InstructionData, Opcode};

fn parse(clif: &str) -> cranelift_codegen::ir::Function {
    cranelift_reader::parse_functions(clif)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
}

const SPLAT_THROUGH_MEMORY: &str = "
function %splat() -> f32x8 {
    ss0 = explicit_slot 32, align = 32

block0:
    v0 = stack_addr.i64 ss0
    v1 = f32const 0x1.000000p0
    store notrap v1, v0
    store notrap v1, v0+4
    store notrap v1, v0+8
    store notrap v1, v0+12
    store notrap v1, v0+16
    store notrap v1, v0+20
    store notrap v1, v0+24
    store notrap v1, v0+28
    v2 = load.f32x8 notrap v0
    return v2
}";



const UNKNOWN_OVERWRITE: &str = "
function %unknown(f32) -> f32x8 {
    ss0 = explicit_slot 32, align = 32

block0(v3: f32):
    v0 = stack_addr.i64 ss0
    v1 = f32const 0x1.000000p0
    store notrap v1, v0
    store notrap v1, v0+4
    store notrap v1, v0+8
    store notrap v1, v0+12
    store notrap v3, v0+16
    store notrap v1, v0+20
    store notrap v1, v0+24
    store notrap v1, v0+28
    v2 = load.f32x8 notrap v0
    return v2
}";

#[test]
fn scalar_constant_stores_become_wide_vconst() {
    let mut func = parse(SPLAT_THROUGH_MEMORY);
    assert_eq!(
        pliron_clif_opt::vecsel::forward_wide_const_loads(&mut func),
        1
    );
    let mut vconsts = 0;
    let mut wide_loads = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::UnaryConst {
                    opcode: Opcode::Vconst,
                    constant_handle,
                } => {
                    assert_eq!(func.dfg.constants.get(constant_handle).as_slice().len(), 32);
                    vconsts += 1;
                }
                InstructionData::Load { .. } => wide_loads += 1,
                _ => {}
            }
        }
    }
    assert_eq!(vconsts, 1);
    assert_eq!(wide_loads, 0);
}


#[test]
fn unknown_lane_store_prevents_wide_vconst() {
    let mut func = parse(UNKNOWN_OVERWRITE);
    assert_eq!(
        pliron_clif_opt::vecsel::forward_wide_const_loads(&mut func),
        0
    );
    let wide_loads = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Load { .. }))
        .count();
    assert_eq!(wide_loads, 1);
}
