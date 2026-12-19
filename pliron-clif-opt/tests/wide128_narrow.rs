//! `wide128` with `PLIRON_WIDE128_NARROW=1`: sub-64-bit `uextend.i128`
//! (foldhash's `write_u32` on `NodeIndex(u32)`, `write_u16`, `write_u8`)
//! splits into `iconcat (uextend.i64 x), 0` so zero shifts and `bor 0, x`
//! fold cleanly instead of leaving 128-bit shifts to codegen.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn count(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

fn run(src: &str) -> (Function, Function, usize) {
    unsafe { std::env::set_var("PLIRON_WIDE128_NARROW", "1") };
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::wide128::run(&mut after, true);
    cranelift_codegen::verify_function(
        &after,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("invalid after wide128: {e}\n{after}"));
    let cfg = Config { trials: 2048, ..Config::default() };
    check(&before, &after, &Facts::default(), &cfg)
        .unwrap_or_else(|m| panic!("wide128_narrow changed behaviour: {m:?}\n{after}"));
    (before, after, k)
}

#[test]
fn foldhash_sponge_u32_folds() {
    let (_, after, k) = run(
        "function %f(i32) -> i64, i64 {
    block0(v0: i32):
        v1 = iconst.i64 0
        v2 = iconcat v1, v1
        v3 = uextend.i128 v0
        v4 = iconst.i8 0
        v5 = iconst.i8 127
        v6 = band v4, v5
        v7 = uextend.i128 v6
        v8 = ishl v3, v7
        v9 = bor v2, v8
        v10, v11 = isplit v9
        return v10, v11
    }",
    );
    assert!(k >= 4, "{after}");
    assert_eq!(count(&after, Opcode::Ishl), 0, "{after}");
    assert_eq!(count(&after, Opcode::Isplit), 0, "{after}");
    assert!(!after.display().to_string().contains("bor.i128"), "{after}");
    assert!(!after.display().to_string().contains("= bor v2,"), "{after}");
}

#[test]
fn foldhash_sponge_u16_and_u8_fold() {
    for ty in ["i16", "i8"] {
        let src = format!(
            "function %f({ty}) -> i64, i64 {{
    block0(v0: {ty}):
        v1 = iconst.i64 0
        v2 = iconcat v1, v1
        v3 = uextend.i128 v0
        v4 = iconst.i8 64
        v5 = uextend.i128 v4
        v6 = ishl v3, v5
        v7 = bor v2, v6
        v8, v9 = isplit v7
        return v8, v9
    }}"
        );
        let (_, after, k) = run(&src);
        assert!(k >= 4, "{ty}:\n{after}");
        assert_eq!(count(&after, Opcode::Ishl), 0, "{ty}:\n{after}");
        assert_eq!(count(&after, Opcode::Isplit), 0, "{ty}:\n{after}");
    }
}
