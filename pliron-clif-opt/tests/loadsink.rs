//! `loadsink` (`PLIRON_LOADSINK=1`): a `notrap` load that only one
//! successor's region reads moves to the top of that successor; pure
//! values stay. tokio's `<RestoreOnPending as Drop>::drop` loaded its
//! budget's payload byte on entry and stored it only on the slow arm, so
//! the `ldrb` ran on every early return. A load below a store, a load the
//! branch block itself reads, and a load into a successor with another
//! predecessor stay.

use cranelift_codegen::ir::{Function, Opcode};

const SRC: &str = r#"
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = load.i8 notrap v0
    v3 = load.i8 notrap v0+1
    v4 = iconst.i64 3
    v5 = iadd v1, v4
    brif v2, block1, block2

block1:
    v6 = uextend.i64 v3
    v7 = iadd v6, v5
    store.i64 notrap v7, v1
    return v7

block2:
    return v0
}
"#;

fn block_of_load(f: &Function, off: &str) -> String {
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == Opcode::Load && f.dfg.display_inst(i).to_string().ends_with(off) {
                return b.to_string();
            }
        }
    }
    panic!("no load at {off}")
}

fn block_of(f: &Function, op: Opcode) -> String {
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == op {
                return b.to_string();
            }
        }
    }
    panic!("no {op}")
}

fn run(src: &str) -> Function {
    let mut f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    pliron_clif_opt::guardsink::run_loads(&mut f);
    cranelift_codegen::verifier::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
    f
}

#[test]
fn a_load_read_only_on_one_arm_moves_there() {
    let f = run(SRC);
    assert_eq!(block_of_load(&f, "v0+1"), "block1", "{}", f.display());
    // The branch reads the first load; the pure add stays (loads only).
    assert_eq!(block_of_load(&f, "v0"), "block0", "{}", f.display());
    assert_eq!(block_of(&f, Opcode::Iadd), "block0", "{}", f.display());
}

#[test]
fn a_load_below_a_store_stays() {
    let src = SRC.replace("    v4 = iconst.i64 3\n", "    v4 = iconst.i64 3\n    store.i64 notrap v4, v1\n");
    let f = run(&src);
    assert_eq!(block_of_load(&f, "v0+1"), "block0", "{}", f.display());
}

#[test]
fn a_successor_with_another_predecessor_takes_nothing() {
    let src = SRC
        .replace("    brif v2, block1, block2\n", "    brif v2, block1, block3\nblock3:\n    brif v1, block1, block2\n");
    let f = run(&src);
    assert_eq!(block_of_load(&f, "v0+1"), "block0", "{}", f.display());
}

#[test]
fn a_load_with_a_pair_partner_stays() {
    // `ldp`: two 8-byte loads of one base, 8 apart. The branch block reads
    // the first; the second, read only on one arm, stays with it.
    let src = r#"
function %g(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = load.i64 notrap v0
    v3 = load.i64 notrap v0+8
    brif v2, block1, block2

block1:
    v4 = iadd v3, v1
    return v4

block2:
    return v0
}
"#;
    let f = run(src);
    assert_eq!(block_of_load(&f, "v0+8"), "block0", "{}", f.display());
    // An 8-byte load 16 away is no partner: it moves.
    let f = run(&src.replace("v0+8", "v0+16"));
    assert_eq!(block_of_load(&f, "v0+16"), "block1", "{}", f.display());
}

#[test]
fn a_branch_inside_a_loop_keeps_its_loads() {
    let src = r#"
function %h(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block3(v1)

block3(v9: i64):
    v2 = load.i8 notrap v0
    v3 = load.i8 notrap v0+1
    brif v2, block1, block2

block1:
    v6 = uextend.i64 v3
    v7 = iadd v6, v9
    brif v7, block3(v7), block2

block2:
    return v0
}
"#;
    let f = run(src);
    assert_eq!(block_of_load(&f, "v0+1"), "block3", "{}", f.display());
}

#[test]
fn loadsink_ret_sinks_only_past_leaf_return() {
    let mut f: Function = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    pliron_clif_opt::guardsink::run_loads_ret(&mut f);
    cranelift_codegen::verifier::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap();
    assert_eq!(block_of_load(&f, "v0+1"), "block1", "{}", f.display());

    let nonleaf = SRC.replace(
        "block2:\n    return v0\n",
        "block2:\n    store.i64 notrap v0, v1\n    return v0\n",
    );
    let mut g: Function = cranelift_reader::parse_functions(&nonleaf).unwrap().remove(0);
    pliron_clif_opt::guardsink::run_loads_ret(&mut g);
    cranelift_codegen::verifier::verify_function(
        &g,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap();
    assert_eq!(block_of_load(&g, "v0+1"), "block0", "{}", g.display());
}
