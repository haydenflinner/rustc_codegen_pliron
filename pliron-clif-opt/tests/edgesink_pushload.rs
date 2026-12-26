use cranelift_codegen::ir::Opcode;
use cranelift_reader::parse_functions;
use pliron_clif_opt::edgesink;

fn load_blocks(func: &cranelift_codegen::ir::Function) -> Vec<cranelift_codegen::ir::Block> {
    let mut out = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(func.dfg.insts[i].opcode(), Opcode::Load | Opcode::Uload32) {
                out.push(b);
            }
        }
    }
    out
}

#[test]
fn pushload_sinks_notrap_loads_from_high_load_block_to_single_use_block() {
    let clif = r#"
function u0:0(i64, i64, i32) -> i32 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = load.i32 notrap v0+24
    v4 = load.i32 notrap v0+28
    v5 = load.i32 notrap v0+32
    v6 = load.i32 notrap v0+36
    v7 = load.i32 notrap v0+40
    v8 = load.i32 notrap v0+44
    v9 = icmp ne v2, v8
    brif v9, block1, block3(v8)

block1:
    v10 = load.i32 notrap v1
    v11 = iadd v10, v3
    jump block2(v11)

block2(v12: i32):
    v13 = iadd v12, v4
    v14 = iadd v13, v5
    v15 = iadd v14, v6
    v16 = iadd v15, v7
    jump block3(v16)

block3(v17: i32):
    return v17
}
"#;
    // Without push_loads, all 6 metadata loads stay in block0.
    let mut f_off = parse_functions(clif).unwrap().pop().unwrap();
    edgesink::run_with_opts(&mut f_off, false, false);
    let b0: Vec<_> = f_off.layout.blocks().collect();
    assert_eq!(
        load_blocks(&f_off),
        vec![b0[0], b0[0], b0[0], b0[0], b0[0], b0[0], b0[1]]
    );

    // With push_loads, v3 sinks to block1 and v4..v7 sink straight to block2;
    // only v8 (used in block0's compare) stays in block0.
    let mut f_on = parse_functions(clif).unwrap().pop().unwrap();
    let changed = edgesink::run_with_opts(&mut f_on, false, true);
    assert!(changed >= 5, "expected at least 5 loads sunk, got {changed}");
    let b1: Vec<_> = f_on.layout.blocks().collect();
    assert_eq!(
        load_blocks(&f_on),
        vec![b1[0], b1[1], b1[1], b1[2], b1[2], b1[2], b1[2]],
        "CLIF:\n{f_on}"
    );
}

#[test]
fn pushload_sinks_multi_block_load_to_lca() {
    let clif = r#"
function u0:0(i64, i32, i32) -> i32 {
block0(v0: i64, v1: i32, v2: i32):
    v3 = load.i32 notrap v0+24
    v4 = load.i32 notrap v0+28
    v5 = load.i32 notrap v0+32
    v6 = load.i32 notrap v0+36
    v7 = load.i32 notrap v0+40
    v8 = load.i32 notrap v0+44
    v9 = iadd v4, v5
    v10 = iadd v6, v7
    v11 = iadd v8, v9
    v12 = iadd v10, v11
    v13 = icmp ne v1, v12
    brif v13, block1, block4(v12)

block1:
    v14 = icmp ne v2, v12
    brif v14, block2, block3

block2:
    v15 = iadd v3, v1
    jump block4(v15)

block3:
    v16 = isub v3, v2
    jump block4(v16)

block4(v17: i32):
    return v17
}
"#;
    let mut f = parse_functions(clif).unwrap().pop().unwrap();
    edgesink::run_with_opts(&mut f, false, true);
    let bs: Vec<_> = f.layout.blocks().collect();
    // v3 is used in block2 and block3 -> sinks to their LCA block1.
    assert_eq!(load_blocks(&f).last().copied(), Some(bs[1]), "CLIF:\n{f}");
}

#[test]
fn pushload_respects_store_on_intermediate_path() {
    let clif = r#"
function u0:0(i64, i64, i32) -> i32 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = load.i32 notrap v0+24
    v4 = load.i32 notrap v0+28
    v5 = load.i32 notrap v0+32
    v6 = load.i32 notrap v0+36
    v7 = load.i32 notrap v0+40
    v8 = load.i32 notrap v0+44
    v9 = iadd v4, v5
    v10 = iadd v6, v7
    v11 = iadd v8, v9
    v12 = iadd v10, v11
    v13 = icmp ne v2, v12
    brif v13, block1, block2

block1:
    store notrap v2, v1
    jump block2

block2:
    v14 = iadd v3, v2
    return v14
}
"#;
    let mut f = parse_functions(clif).unwrap().pop().unwrap();
    edgesink::run_with_opts(&mut f, false, true);
    let bs: Vec<_> = f.layout.blocks().collect();
    assert!(
        load_blocks(&f).iter().all(|&b| b == bs[0]),
        "store on path must block sink:\n{f}"
    );
}

#[test]
fn pushload_does_not_sink_into_deeper_loop_or_trapping_or_small_block() {
    let clif = r#"
function u0:0(i64, i32) -> i32 {
block0(v0: i64, v1: i32):
    v2 = load.i32 notrap v0+24
    v3 = load.i32 v0+28
    v4 = load.i32 notrap v0+32
    v5 = load.i32 notrap v0+36
    v6 = load.i32 notrap v0+40
    v7 = load.i32 notrap v0+44
    v8 = load.i32 notrap v0+48
    v9 = iadd v4, v5
    v10 = iadd v6, v7
    v11 = iadd v8, v9
    v12 = iadd v10, v11
    v13 = icmp ne v1, v12
    brif v13, block1(v12), block3(v12)

block1(v14: i32):
    v15 = iadd v14, v2
    v16 = iconst.i32 1
    v17 = isub v1, v16
    v18 = icmp ne v17, v12
    brif v18, block1(v15), block2(v15)

block2(v19: i32):
    v20 = iadd v19, v3
    jump block3(v20)

block3(v21: i32):
    return v21
}
"#;
    let mut f = parse_functions(clif).unwrap().pop().unwrap();
    edgesink::run_with_opts(&mut f, false, true);
    let bs: Vec<_> = f.layout.blocks().collect();
    // Neither v2 (used inside deeper loop block1) nor v3 (trapping load) moves.
    assert!(
        load_blocks(&f).iter().all(|&b| b == bs[0]),
        "CLIF:\n{f}"
    );

    // Small block (< 6 plain loads) stays untouched to preserve load pairing.
    let small = r#"
function u0:0(i64, i32) -> i32 {
block0(v0: i64, v1: i32):
    v2 = load.i32 notrap v0+24
    v3 = load.i32 notrap v0+28
    v4 = icmp ne v1, v3
    brif v4, block1, block2(v3)

block1:
    v5 = iadd v2, v1
    jump block2(v5)

block2(v6: i32):
    return v6
}
"#;
    let mut fs = parse_functions(small).unwrap().pop().unwrap();
    edgesink::run_with_opts(&mut fs, false, true);
    let bss: Vec<_> = fs.layout.blocks().collect();
    assert_eq!(load_blocks(&fs), vec![bss[0], bss[0]]);
}
