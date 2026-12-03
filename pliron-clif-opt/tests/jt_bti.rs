//! aarch64 BTI: the `br_table` default target is reached through the
//! indirect table branch, so it needs the same `bti j` landing pad as the
//! ordinary entries.

#![cfg(target_arch = "aarch64")]

mod jtcommon;

use jtcommon::{compile_func_opts, decode_dispatch, parse};

const BTI_J: u32 = 0xd503_249f;

#[test]
fn default_target_has_bti_landing_pad() {
    let func = parse(r#"
function %bti(i32) -> i64 system_v {
block0(v0: i32):
    br_table v0, block2, [block1, block1]
block1:
    v1 = iconst.i64 1
    return v1
block2:
    v2 = iconst.i64 2
    return v2
}"#);
    let code = compile_func_opts(func, "none", &[("use_bti", "true")]);
    let d = decode_dispatch(&code).expect("no deferred dispatch");
    let default = *d.targets().last().unwrap();
    assert_eq!(code.word(default), BTI_J, "default target missing bti j at {default:#x}");
}
