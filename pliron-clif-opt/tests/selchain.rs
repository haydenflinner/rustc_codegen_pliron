use cranelift_codegen::ir::Function;

#[test]
fn nested_zero_one_equality_selects_merge_to_range_test() {
    let clif = "
function %f(i32, i64, i64) -> i64 system_v {
block0(v0: i32, v1: i64, v2: i64):
    v3 = iconst.i32 0
    v4 = iconst.i32 1
    v5 = icmp eq v0, v3
    v6 = icmp eq v0, v4
    v7 = select v6, v1, v2
    v8 = select v5, v1, v7
    return v8
}";
    let mut f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let n = pliron_clif_opt::vecsel::merge_nested_eq_selects(&mut f);
    assert!(n > 0, "chain was not rewritten");
    let out = f.to_string();
    assert_eq!(out.matches("select").count(), 1, "{out}");
    assert_eq!(out.matches("icmp").count(), 1, "{out}");
    assert!(out.contains("ule"), "{out}");
}
