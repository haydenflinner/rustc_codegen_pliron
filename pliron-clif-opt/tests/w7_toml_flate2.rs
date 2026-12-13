//! Windows appbench shapes: byte-scan predicates compare zero-extended
//! bytes as bytes, letting x64 use byte compares/memory operands instead of
//! word compares of redundant movzx results.

use cranelift_codegen::ir::{Function, InstructionData, Opcode, types};
use pliron_clif_opt::clifpeep::{icmp_u8narrow, ldnarrow};
use pliron_clif_opt::diffcheck::{check, Config, Facts};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn count_typed_loads(f: &Function, ty: cranelift_codegen::ir::Type) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| {
            matches!(f.dfg.insts[i], InstructionData::Load { opcode: Opcode::Load, .. })
                && f.dfg.value_type(f.dfg.first_result(i)) == ty
        })
        .count()
}

#[test]
fn unsigned_byte_compares_narrow_and_reexpose_byte_loads() {
    let before = parse(
        "function %f(i64) -> i8 {
block0(v0: i64):
    v1 = uload8.i32 notrap v0
    v2 = uload8.i32 notrap v0+1
    v3 = icmp ule v1, v2
    return v3
}",
    );
    let mut after = before.clone();
    assert_eq!(icmp_u8narrow(&mut after), 1, "{after}");
    assert_eq!(ldnarrow(&mut after), 2, "{after}");
    let cmp = after
        .layout
        .blocks()
        .flat_map(|b| after.layout.block_insts(b))
        .find(|&i| matches!(after.dfg.insts[i], InstructionData::IntCompare { .. }))
        .expect("compare survived");
    let InstructionData::IntCompare { args, .. } = after.dfg.insts[cmp] else { unreachable!() };
    assert_eq!(after.dfg.value_type(after.dfg.resolve_aliases(args[0])), types::I8, "{after}");
    assert_eq!(after.dfg.value_type(after.dfg.resolve_aliases(args[1])), types::I8, "{after}");
    assert_eq!(count_typed_loads(&after, types::I8), 2, "{after}");
    let s = check(&before, &after, &Facts::default(), &Config { trials: 256, ..Config::default() })
        .unwrap_or_else(|m| panic!("byte compare narrowing changed behaviour: {m:?}\n{after}"));
    assert!(s.compared > 0, "no trial compared: {:?}", s.why);
}

#[test]
fn signed_byte_order_is_not_narrowed() {
    let mut f = parse(
        "function %f(i64) -> i8 {
block0(v0: i64):
    v1 = uload8.i32 notrap v0
    v2 = uload8.i32 notrap v0+1
    v3 = icmp slt v1, v2
    return v3
}",
    );
    assert_eq!(icmp_u8narrow(&mut f), 0, "{f}");
}

#[test]
fn uload8_never_widens_its_memory_read_to_i16() {
    let mut f = parse(
        "function %f(i64) -> i16 {
block0(v0: i64):
    v1 = uload8.i32 notrap v0
    v2 = ireduce.i16 v1
    return v2
}",
    );
    assert_eq!(ldnarrow(&mut f), 0, "{f}");
}
