//! Regression test for parsing 256-bit and 512-bit vector literals in CLIF
//! (`ConstantData::from_str` and `cranelift_reader::parser::Parser::match_uimm128`).
//! Previously `ConstantData::from_str` rejected hex strings longer than 32 digits
//! (128 bits), causing `clif-check` and `rafuzz` to fail parsing functions such as
//! `avx1_fma_f64_ops` (`const0 = 0x<64 hex digits>` / `vconst.f64x4 const0`).

use cranelift_codegen::ir::ConstantData;
use cranelift_reader::parse_functions;

#[test]
fn parses_256_and_512_bit_vector_constants() {
    let hex256 = "0x0000000000000000000000000000000000000000000000000000000000000000";
    let hex256_one = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let hex512 = format!("0x{}", "ab".repeat(64));
    let hex_over = format!("0x{}", "00".repeat(65));

    let c256: ConstantData = hex256.parse().expect("256-bit literal should parse");
    assert_eq!(c256.len(), 32);
    assert_eq!(c256.to_string(), hex256);

    let c512: ConstantData = hex512.parse().expect("512-bit literal should parse");
    assert_eq!(c512.len(), 64);
    assert_eq!(c512.to_string(), hex512);

    assert!(
        hex_over.parse::<ConstantData>().is_err(),
        ">512-bit literal should be rejected"
    );

    let src = format!(
        "\
function %avx_const() -> f64x4 {{
    const0 = {hex256}
block0:
    v0 = vconst.f64x4 const0
    v1 = vconst.i64x4 {hex256_one}
    v2 = bitcast.f64x4 little v1
    v3 = fadd.f64x4 v0, v2
    return v3
}}"
    );
    let fs = parse_functions(&src).expect("should parse avx1_fma_f64_ops-shaped CLIF");
    assert_eq!(fs.len(), 1);
    assert_eq!(fs[0].dfg.constants.iter().next().unwrap().1.len(), 32);

    // Oversized hex literal for a 128-bit vector must return Err, not panic in expand_to.
    let bad = format!(
        "\
function %bad() -> i32x4 {{
block0:
    v0 = vconst.i32x4 {hex256_one}
    return v0
}}"
    );
    assert!(
        parse_functions(&bad).is_err(),
        "32-byte literal into 16-byte vconst.i32x4 must fail cleanly"
    );
}
