//! `memwide`: adjacent qword swaps/copies become one 16-byte vector
//! access per side. Positive tests must fail without the pass; negative
//! tests cover the overlap, escape and trap legality edges.

use cranelift_codegen::ir::{Function, InstructionData, Opcode};

fn opt(src: &str) -> (Function, usize) {
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let n = pliron_clif_opt::memwide::run(&mut f);
    cranelift_codegen::verifier::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    (f, n)
}

/// (opcode, type bits) of every load/store in layout order.
fn mem_seq(f: &Function) -> Vec<(Opcode, u32)> {
    let mut v = vec![];
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            match f.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    ..
                } => v.push((Opcode::Load, f.dfg.value_type(f.dfg.first_result(i)).bits())),
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    ..
                } => v.push((Opcode::Store, f.dfg.value_type(args[0]).bits())),
                _ => {}
            }
        }
    }
    v
}

/// PikeVM's `ActiveStates` swap: two contiguous qword fields at +24/+32
/// exchanged with the contiguous qwords at +120/+128.
const SWAP16: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0+24
    v11 = load.i64 notrap v0+120
    store notrap v11, v0+24
    store notrap v10, v0+120
    v12 = load.i64 notrap v0+32
    v13 = load.i64 notrap v0+128
    store notrap v13, v0+32
    store notrap v12, v0+128
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn adjacent_swap_qwords_become_vector() {
    let (f, n) = opt(SWAP16);
    assert_eq!(n, 1, "{}", f.display());
    assert_eq!(
        mem_seq(&f),
        vec![
            (Opcode::Load, 128),
            (Opcode::Load, 128),
            (Opcode::Store, 128),
            (Opcode::Store, 128)
        ],
        "{}",
        f.display()
    );
}

/// A four-qword swap is two independent vector pieces.
const SWAP32: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0+24
    v11 = load.i64 notrap v0+120
    store notrap v11, v0+24
    store notrap v10, v0+120
    v12 = load.i64 notrap v0+32
    v13 = load.i64 notrap v0+128
    store notrap v13, v0+32
    store notrap v12, v0+128
    v14 = load.i64 notrap v0+40
    v15 = load.i64 notrap v0+136
    store notrap v15, v0+40
    store notrap v14, v0+136
    v16 = load.i64 notrap v0+48
    v17 = load.i64 notrap v0+144
    store notrap v17, v0+48
    store notrap v16, v0+144
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn swap_run_vectorizes_each_16_bytes() {
    let (f, n) = opt(SWAP32);
    assert_eq!(n, 2, "{}", f.display());
    assert_eq!(mem_seq(&f).len(), 8, "{}", f.display());
    assert!(
        mem_seq(&f).iter().all(|&(_, bits)| bits == 128),
        "{}",
        f.display()
    );
}

/// Interleaved adjacent qword copies also halve the memory-access count.
const COPY16: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0
    store notrap v10, v0+32
    v11 = load.i64 notrap v0+8
    store notrap v11, v0+40
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn adjacent_copy_qwords_become_vector() {
    let (f, n) = opt(COPY16);
    assert_eq!(n, 1, "{}", f.display());
    assert_eq!(
        mem_seq(&f),
        vec![(Opcode::Load, 128), (Opcode::Store, 128)],
        "{}",
        f.display()
    );
}

/// The second source qword overlaps the first destination store: the
/// original scalar load/store order is observable and must remain.
const COPY_OVERLAP: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0
    store notrap v10, v0+8
    v11 = load.i64 notrap v0+8
    store notrap v11, v0+16
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn overlapping_copy_stays_scalar() {
    let (f, n) = opt(COPY_OVERLAP);
    assert_eq!(n, 0, "{}", f.display());
    assert!(
        mem_seq(&f).iter().all(|&(_, bits)| bits == 64),
        "{}",
        f.display()
    );
}

/// Partially overlapping swap ranges make the second qword load observe
/// the first swap's stores; no wide preload is legal.
const SWAP_OVERLAP: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0
    v11 = load.i64 notrap v0+8
    store notrap v11, v0
    store notrap v10, v0+8
    v12 = load.i64 notrap v0+8
    v13 = load.i64 notrap v0+16
    store notrap v13, v0+8
    store notrap v12, v0+16
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn overlapping_swap_stays_scalar() {
    let (f, n) = opt(SWAP_OVERLAP);
    assert_eq!(n, 0, "{}", f.display());
    assert!(
        mem_seq(&f).iter().all(|&(_, bits)| bits == 64),
        "{}",
        f.display()
    );
}

/// A swapped qword consumed elsewhere is extracted from the wide vector
/// instead of keeping a duplicate scalar memory load.
const SWAP_EXTRA_USE: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap v0+24
    v11 = load.i64 notrap v0+120
    store notrap v11, v0+24
    store notrap v10, v0+120
    v12 = load.i64 notrap v0+32
    v13 = load.i64 notrap v0+128
    store notrap v13, v0+32
    store notrap v12, v0+128
    v20 = iadd v10, v12
    return v20
}";

#[test]
fn swap_value_with_extra_use_is_extracted() {
    let (f, n) = opt(SWAP_EXTRA_USE);
    assert_eq!(n, 1, "{}", f.display());
    assert_eq!(
        mem_seq(&f),
        vec![
            (Opcode::Load, 128),
            (Opcode::Load, 128),
            (Opcode::Store, 128),
            (Opcode::Store, 128)
        ],
        "{}",
        f.display()
    );
    let extracts = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Extractlane)
        .count();
    assert_eq!(extracts, 2, "{}", f.display());
}

/// Without `notrap` on every access the wide access could introduce a
/// trap at the seam that neither narrow access was required to have.
const SWAP_TRAPPING: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 v0+24
    v11 = load.i64 notrap v0+120
    store notrap v11, v0+24
    store notrap v10, v0+120
    v12 = load.i64 notrap v0+32
    v13 = load.i64 notrap v0+128
    store notrap v13, v0+32
    store notrap v12, v0+128
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn trapping_swap_stays_scalar() {
    let (f, n) = opt(SWAP_TRAPPING);
    assert_eq!(n, 0, "{}", f.display());
    assert!(
        mem_seq(&f).iter().all(|&(_, bits)| bits == 64),
        "{}",
        f.display()
    );
}

/// Volatile accesses have width- and ordering-visible semantics even
/// when adjacent, so they stay scalar.
const SWAP_VOLATILE: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v10 = load.i64 notrap volatile v0+24
    v11 = load.i64 notrap volatile v0+120
    store notrap volatile v11, v0+24
    store notrap volatile v10, v0+120
    v12 = load.i64 notrap volatile v0+32
    v13 = load.i64 notrap volatile v0+128
    store notrap volatile v13, v0+32
    store notrap volatile v12, v0+128
    v20 = iconst.i64 0
    return v20
}";

#[test]
fn volatile_swap_stays_scalar() {
    let (f, n) = opt(SWAP_VOLATILE);
    assert_eq!(n, 0, "{}", f.display());
    assert!(
        mem_seq(&f).iter().all(|&(_, bits)| bits == 64),
        "{}",
        f.display()
    );
}
