//! `PLIRON_CONST_BYTE=1`: `memcmpk` folds 1-byte constant operands (such as
//! `s == "i"` or `s == "s"`) directly to `iconst.i32`, and `clif_constload`
//! folds 1-byte `load.i8`/`uload8` from 1-byte immutable data objects.

use cranelift_codegen::ir::Opcode;

#[test]
fn memcmpk_folds_one_byte_const_operand() {
    unsafe {
        std::env::set_var("PLIRON_CONST_BYTE", "1");
    }
    let src = "function %f(i64) -> i32 {
    gv0 = symbol colocated u1:7
    sig0 = (i64, i64, i64) -> i32
    fn0 = %Memcmp sig0
block0(v0: i64):
    v1 = symbol_value.i64 gv0
    v2 = iconst.i64 1
    v3 = call fn0(v0, v1, v2)
    return v3
}";
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut tables = pliron_clif_opt::memcmpk::Tables::default();
    tables.insert(7, std::sync::Arc::from(&b"\xff"[..]));

    // Little-endian with 1-byte table: only the argument load remains and the
    // constant byte is zero-extended to i32 (255, not -1).
    let mut f = before.clone();
    assert_eq!(pliron_clif_opt::memcmpk::run_with(&mut f, &[], "f", &tables, true), 1);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    let text = f.display().to_string();
    let uloads = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Uload8)
        .count();
    assert_eq!(uloads, 1, "{text}");
    assert!(text.contains("iconst.i32 255"), "{text}");

    // Empty table: both loads stay.
    let mut g = before.clone();
    assert_eq!(
        pliron_clif_opt::memcmpk::run_with(
            &mut g,
            &[],
            "f",
            &pliron_clif_opt::memcmpk::Tables::default(),
            true,
        ),
        1
    );
    let uloads_empty = g
        .layout
        .blocks()
        .flat_map(|b| g.layout.block_insts(b))
        .filter(|&i| g.dfg.insts[i].opcode() == Opcode::Uload8)
        .count();
    assert_eq!(uloads_empty, 2, "{}", g.display());

    // Constant on the LHS (`memcmp("i", p, 1)`) also folds to unsigned byte.
    let mut tables_lhs = pliron_clif_opt::memcmpk::Tables::default();
    tables_lhs.insert(7, std::sync::Arc::from(&b"i"[..]));
    let src_lhs = "function %f(i64) -> i32 {
    gv0 = symbol colocated u1:7
    sig0 = (i64, i64, i64) -> i32
    fn0 = %Memcmp sig0
block0(v0: i64):
    v1 = symbol_value.i64 gv0
    v2 = iconst.i64 1
    v3 = call fn0(v1, v0, v2)
    return v3
}";
    let mut h = cranelift_reader::parse_functions(src_lhs).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::memcmpk::run_with(&mut h, &[], "f", &tables_lhs, true), 1);
    let htext = h.display().to_string();
    assert!(htext.contains("iconst.i32 105"), "{htext}");

    // Direct 1-byte `load.i8` from a 1-byte immutable object folds via
    // `fold_const_loads` too (as in `eq_ignore_ascii_case("i")` after loop
    // peeling / jump threading exposes the symbol).
    let src_ld = "function %f() -> i8 {
    gv0 = symbol colocated u1:7
block0:
    v0 = symbol_value.i64 gv0
    v1 = load.i8 notrap v0
    return v1
}";
    let mut k = cranelift_reader::parse_functions(src_ld).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::memcmpk::fold_const_loads(&mut k, &tables_lhs, true), 1);
    assert!(k.display().to_string().contains("iconst.i8 105"), "{}", k.display());
}
