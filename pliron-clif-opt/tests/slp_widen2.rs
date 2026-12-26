//! `PLIRON_SLP_WIDEN2`: 32-byte (2-vector) widening SLP store groups
//! (`16x i16`, `8x i32`, `4x i64`) fed by a 128-bit narrow vector (`i8x16`,
//! `i16x8`, `i32x4`), including `popcnt.i8x16` (`UnalignedBitChunk::count_ones`).

use cranelift_codegen::ir::{Function, Opcode, types};
use cranelift_reader::parse_functions;
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;

fn make_popcnt_widen_clif() -> String {
    // Matches `UnalignedBitChunk::count_ones`: `v_ptr` is a loop-carried
    // pointer param and `ss0` is also scanned by a post-loop pointer-param
    // flush loop (`block2`), exercising `slot_disjoint_from_ptr`.
    let mut s = String::from(
        "function %popcnt_lanes(i64, i64) -> i16 {\n\
         ss0 = explicit_slot 32\n\
         block0(v0: i64, v1: i64):\n\
             v2 = stack_addr.i64 ss0\n\
             jump block1(v0)\n\
         block1(v3: i64):\n",
    );
    let mut nxt = 4usize;
    for k in 0..16usize {
        let b0 = nxt; nxt += 1;
        let b1 = nxt; nxt += 1;
        let b2 = nxt; nxt += 1;
        let b3 = nxt; nxt += 1;
        let acc = nxt; nxt += 1;
        let p0 = nxt; nxt += 1;
        let p1 = nxt; nxt += 1;
        let s01 = nxt; nxt += 1;
        let p2 = nxt; nxt += 1;
        let s012 = nxt; nxt += 1;
        let p3 = nxt; nxt += 1;
        let sum = nxt; nxt += 1;
        let ext = nxt; nxt += 1;
        let new_acc = nxt; nxt += 1;
        let off = k * 2;
        s.push_str(&format!(
            "    v{b0} = load.i8 notrap v3+{}\n\
                 v{b1} = load.i8 notrap v3+{}\n\
                 v{b2} = load.i8 notrap v3+{}\n\
                 v{b3} = load.i8 notrap v3+{}\n\
                 v{acc} = load.i16 notrap v2+{off}\n\
                 v{p0} = popcnt v{b0}\n\
                 v{p1} = popcnt v{b1}\n\
                 v{s01} = iadd v{p0}, v{p1}\n\
                 v{p2} = popcnt v{b2}\n\
                 v{s012} = iadd v{s01}, v{p2}\n\
                 v{p3} = popcnt v{b3}\n\
                 v{sum} = iadd v{s012}, v{p3}\n\
                 v{ext} = uextend.i16 v{sum}\n\
                 v{new_acc} = iadd v{acc}, v{ext}\n\
                 store notrap v{new_acc}, v2+{off}\n",
            k,
            16 + k,
            32 + k,
            48 + k
        ));
    }
    let step = nxt; nxt += 1;
    let next_ptr = nxt; nxt += 1;
    let cmp = nxt; nxt += 1;
    let fptr = nxt; nxt += 1;
    let z = nxt; nxt += 1;
    let p_fp = nxt; nxt += 1;
    let p_sum = nxt; nxt += 1;
    let p_end = nxt; nxt += 1;
    let flv = nxt; nxt += 1;
    let fns = nxt; nxt += 1;
    let f2 = nxt; nxt += 1;
    let fnp = nxt; nxt += 1;
    let fc = nxt; nxt += 1;
    let f32 = nxt; nxt += 1;
    let fend = nxt;
    s.push_str(&format!(
        "    v{step} = iconst.i64 64\n\
             v{next_ptr} = iadd v3, v{step}\n\
             v{cmp} = icmp ne v{next_ptr}, v1\n\
             brif v{cmp}, block1(v{next_ptr}), block2\n\
         block2:\n\
             v{fptr} = stack_addr.i64 ss0\n\
             v{f32} = iconst.i64 32\n\
             v{fend} = iadd v{fptr}, v{f32}\n\
             v{z} = iconst.i16 0\n\
             jump block3(v{fptr}, v{z}, v{fend})\n\
         block3(v{p_fp}: i64, v{p_sum}: i16, v{p_end}: i64):\n\
             v{flv} = load.i16 notrap v{p_fp}\n\
             v{fns} = iadd v{p_sum}, v{flv}\n\
             v{f2} = iconst.i64 2\n\
             v{fnp} = iadd v{p_fp}, v{f2}\n\
             v{fc} = icmp ne v{fnp}, v{p_end}\n\
             brif v{fc}, block3(v{fnp}, v{fns}, v{p_end}), block4(v{fns})\n\
         block4(v{nxt}: i16):\n\
             return v{nxt}\n\
         }}\n",
        nxt = fend + 1
    ));
    s
}

fn make_u16_to_u32_widen_clif() -> String {
    let mut s = String::from(
        "function %widen_u16_u32(i64) -> i32 {\n\
         ss0 = explicit_slot 32\n\
         block0(v0: i64):\n\
             v1 = stack_addr.i64 ss0\n",
    );
    let mut nxt = 2usize;
    for k in 0..8usize {
        let a = nxt; nxt += 1;
        let acc = nxt; nxt += 1;
        let ext = nxt; nxt += 1;
        let new_acc = nxt; nxt += 1;
        let in_off = k * 2;
        let out_off = k * 4;
        s.push_str(&format!(
            "    v{a} = load.i16 notrap v0+{in_off}\n\
                 v{acc} = load.i32 notrap v1+{out_off}\n\
                 v{ext} = uextend.i32 v{a}\n\
                 v{new_acc} = iadd v{acc}, v{ext}\n\
                 store notrap v{new_acc}, v1+{out_off}\n"
        ));
    }
    let ret = nxt;
    s.push_str(&format!(
        "    v{ret} = load.i32 notrap v1+0\n\
             return v{ret}\n\
         }}\n"
    ));
    s
}

fn run_slp(clif: &str) -> Function {
    if std::env::var_os("PLIRON_SLP_WIDEN2").is_none() {
        // SAFETY: `PLIRON_SLP_WIDEN2=0` overrides this to verify the test
        // fails without the transform.
        unsafe { std::env::set_var("PLIRON_SLP_WIDEN2", "1"); }
    }
    let mut f = parse_functions(clif).unwrap().remove(0);
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    pliron_clif_opt::slp::run(&mut f, &mut an, &na, true, false);
    f
}

#[test]
fn packs_16x_popcnt_i8_widening_to_i16x8_pair() {
    let f = run_slp(&make_popcnt_widen_clif());
    let mut popcnt_i8x16 = 0usize;
    let mut uwiden_lo = 0usize;
    let mut uwiden_hi = 0usize;
    let mut store_i16x8 = 0usize;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            let op = f.dfg.insts[i].opcode();
            if op == Opcode::Popcnt
                && f.dfg.value_type(f.dfg.first_result(i)) == types::I8X16
            {
                popcnt_i8x16 += 1;
            } else if op == Opcode::UwidenLow {
                uwiden_lo += 1;
            } else if op == Opcode::UwidenHigh {
                uwiden_hi += 1;
            } else if op == Opcode::Store
                && f.dfg.value_type(f.dfg.inst_args(i)[0]) == types::I16X8
            {
                store_i16x8 += 1;
            }
        }
    }
    assert_eq!(popcnt_i8x16, 4, "expected 4x popcnt.i8x16:\n{f}");
    assert_eq!(uwiden_lo, 1, "expected 1x uwiden_low:\n{f}");
    assert_eq!(uwiden_hi, 1, "expected 1x uwiden_high:\n{f}");
    assert_eq!(store_i16x8, 2, "expected 2x store.i16x8:\n{f}");
}

#[test]
fn packs_8x_u16_widening_to_i32x4_pair() {
    let f = run_slp(&make_u16_to_u32_widen_clif());
    let mut uwiden_lo = 0usize;
    let mut uwiden_hi = 0usize;
    let mut store_i32x4 = 0usize;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            let op = f.dfg.insts[i].opcode();
            if op == Opcode::UwidenLow {
                uwiden_lo += 1;
            } else if op == Opcode::UwidenHigh {
                uwiden_hi += 1;
            } else if op == Opcode::Store
                && f.dfg.value_type(f.dfg.inst_args(i)[0]) == types::I32X4
            {
                store_i32x4 += 1;
            }
        }
    }
    assert_eq!(uwiden_lo, 1, "expected 1x uwiden_low:\n{f}");
    assert_eq!(uwiden_hi, 1, "expected 1x uwiden_high:\n{f}");
    assert_eq!(store_i32x4, 2, "expected 2x store.i32x4:\n{f}");
}
