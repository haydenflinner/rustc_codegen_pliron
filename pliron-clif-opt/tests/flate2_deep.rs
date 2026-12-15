//! Deeper hot-loop shapes from miniz_oxide's deflate compressor.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Function, Inst, InstructionData, Opcode};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify(f: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(f, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

fn insts(f: &Function) -> impl Iterator<Item = Inst> + '_ {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b))
}

/// `find_match` clamps `match_len` to at least one, then tests
/// `match_len - 1 >= MAX_MATCH_LEN` at every probe. With the clamp the
/// decrement cannot wrap, so the compare can count the original length
/// directly; the decremented value otherwise stays live across the whole
/// unrolled probe chain just for this boundary test.
const CLAMPED_LEN_MINUS_ONE: &str = "function u0:0(i32) -> i8 fast {
block0(v0: i32):
    v1 = iconst.i32 1
    v2 = umax.i32 v0, v1
    v3 = uextend.i64 v2
    v4 = iconst.i64 1
    v5 = isub.i64 v3, v4
    v6 = iconst.i64 258
    v7 = icmp uge v5, v6
    return v7
}";

#[test]
fn clamped_match_len_boundary_drops_minus_one() {
    let mut f = parse(CLAMPED_LEN_MINUS_ONE);
    verify(&f);
    pliron_clif_opt::clifpeep::iconst128(&mut f, true, true, true);
    verify(&f);

    assert!(
        !insts(&f).any(|i| f.dfg.insts[i].opcode() == Opcode::Isub),
        "wrapping decrement survived:\n{}",
        f.display()
    );
    let cmp = insts(&f)
        .find(|&i| {
            matches!(
                f.dfg.insts[i],
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: IntCC::UnsignedGreaterThanOrEqual,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("unsigned boundary compare missing:\n{}", f.display()));
    let InstructionData::IntCompare { args, .. } = f.dfg.insts[cmp] else {
        unreachable!()
    };
    let d = f
        .dfg
        .value_def(f.dfg.resolve_aliases(args[0]))
        .inst()
        .unwrap();
    assert!(
        matches!(
            f.dfg.insts[d],
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                ..
            }
        ),
        "compare does not use the undecremented length:\n{}",
        f.display()
    );
}

#[test]
fn unclamped_len_minus_one_is_not_rewritten() {
    // Without the nonzero proof `0 - 1` wraps to UINT_MAX, so the
    // unsigned compare is not the same as a test on the original length.
    let src = CLAMPED_LEN_MINUS_ONE.replace("v3 = uextend.i64 v2", "v3 = uextend.i64 v0");
    let mut f = parse(&src);
    verify(&f);
    pliron_clif_opt::clifpeep::iconst128(&mut f, true, true, true);
    verify(&f);
    assert!(
        insts(&f).any(|i| f.dfg.insts[i].opcode() == Opcode::Isub),
        "potentially wrapping decrement was rewritten:\n{}",
        f.display()
    );
}

/// The loop-carried form that matters in `find_match`: the initial
/// length reaches the probe loop either as a literal small positive
/// length or through an edge that proves it nonzero, and the backedge
/// carries another positive length. The boundary decrement is removable
/// only after proving that phi nonzero across the control-flow merge.
const LOOP_CARRIED_CLAMPED_LEN: &str = "function u0:0(i32) -> i8 fast {
block0(v0: i32):
    v1 = iconst.i32 0
    v2 = icmp eq v0, v1
    brif v2, block1, block2

block1:
    v3 = iconst.i32 2
    jump block3(v3)

block2:
    jump block3(v0)

block3(v10: i32):
    jump block4(v10)

block4(v20: i32):
    v21 = uextend.i64 v20
    v22 = iconst.i64 1
    v23 = isub v21, v22
    v24 = iconst.i64 258
    v25 = icmp uge v23, v24
    brif v25, block6, block5

block5:
    v26 = iconst.i32 1
    jump block4(v26)

block6:
    return v25
}";

#[test]
fn loop_carried_clamped_match_len_drops_minus_one() {
    let mut f = parse(LOOP_CARRIED_CLAMPED_LEN);
    verify(&f);
    pliron_clif_opt::clifpeep::iconst128(&mut f, true, true, true);
    verify(&f);
    let cmp = insts(&f)
        .find(|&i| {
            matches!(
                f.dfg.insts[i],
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: IntCC::UnsignedGreaterThanOrEqual,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("unsigned boundary compare missing:\n{}", f.display()));
    let InstructionData::IntCompare { args, .. } = f.dfg.insts[cmp] else {
        unreachable!()
    };
    let d = f
        .dfg
        .value_def(f.dfg.resolve_aliases(args[0]))
        .inst()
        .unwrap();
    assert!(
        matches!(
            f.dfg.insts[d],
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                ..
            }
        ),
        "loop phi compare kept the decrement:\n{}",
        f.display()
    );
}

#[test]
fn loop_carried_unclamped_len_is_not_rewritten() {
    let src = LOOP_CARRIED_CLAMPED_LEN.replace("    jump block3(v3)", "    jump block3(v0)");
    let mut f = parse(&src);
    verify(&f);
    pliron_clif_opt::clifpeep::iconst128(&mut f, true, true, true);
    verify(&f);
    let cmp = insts(&f)
        .find(|&i| {
            matches!(
                f.dfg.insts[i],
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: IntCC::UnsignedGreaterThanOrEqual,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("unsigned boundary compare missing:\n{}", f.display()));
    let InstructionData::IntCompare { args, .. } = f.dfg.insts[cmp] else {
        unreachable!()
    };
    let d = f
        .dfg
        .value_def(f.dfg.resolve_aliases(args[0]))
        .inst()
        .unwrap();
    assert!(
        matches!(
            f.dfg.insts[d],
            InstructionData::Binary {
                opcode: Opcode::Isub | Opcode::Iadd,
                ..
            }
        ),
        "potentially zero loop phi was rewritten:\n{}",
        f.display()
    );
}

/// Fuller reduced shape of miniz's probe loop: the next length is
/// `min(probe_len as u32, 258)`, where `probe_len` is computed by an
/// inner byte-chunk loop whose q position starts at `base + 2` and
/// advances by 8 under a small counted bound. Proving the outer phi
/// nonzero requires both control-flow induction and the proof that the
/// wide probe length survives `ireduce` unchanged.
const COUNTED_PROBE_LEN: &str = "function u0:0(i32, i64) -> i8 fast {
block0(v0: i32, v100: i64):
    v1 = iconst.i32 0
    v2 = icmp eq v0, v1
    brif v2, block1, block2

block1:
    v3 = iconst.i32 2
    jump block3(v3)

block2:
    jump block3(v0)

block3(v10: i32):
    jump block4(v10)

block4(v20: i32):
    v21 = uextend.i64 v20
    v22 = iconst.i64 1
    v23 = isub v21, v22
    v24 = iconst.i64 258
    v25 = icmp uge v23, v24
    brif v25, block10, block5

block5:
    v30 = iconst.i64 0x7fff
    v31 = band v100, v30
    v32 = iconst.i64 2
    v33 = iadd v31, v32
    v34 = iconst.i32 0
    jump block6(v34, v33)

block6(v40: i32, v41: i64):
    v42 = isub v41, v31
    v43 = ctz v100
    v44 = iconst.i64 3
    v45 = ushr v43, v44
    v46 = iadd v42, v45
    v47 = icmp ugt v46, v21
    brif v47, block7, block10

block7:
    v50 = ireduce.i32 v46
    v51 = iconst.i32 258
    v52 = umin v50, v51
    v53 = iconst.i32 1
    v54 = iadd v40, v53
    v55 = iconst.i64 8
    v56 = iadd v41, v55
    v57 = iconst.i32 255
    v58 = icmp slt v54, v57
    brif v58, block6(v54, v56), block8

block8:
    jump block4(v52)

block10:
    return v25
}";

#[test]
fn counted_probe_len_supports_loop_carried_boundary_rewrite() {
    let mut f = parse(COUNTED_PROBE_LEN);
    verify(&f);
    pliron_clif_opt::clifpeep::iconst128(&mut f, true, true, true);
    verify(&f);
    let cmp = insts(&f)
        .find(|&i| {
            matches!(
                f.dfg.insts[i],
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: IntCC::UnsignedGreaterThanOrEqual,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("unsigned boundary compare missing:\n{}", f.display()));
    let InstructionData::IntCompare { args, .. } = f.dfg.insts[cmp] else {
        unreachable!()
    };
    let d = f
        .dfg
        .value_def(f.dfg.resolve_aliases(args[0]))
        .inst()
        .unwrap();
    assert!(
        matches!(
            f.dfg.insts[d],
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                ..
            }
        ),
        "counted probe-length shape kept the decrement:\n{}",
        f.display()
    );
}
