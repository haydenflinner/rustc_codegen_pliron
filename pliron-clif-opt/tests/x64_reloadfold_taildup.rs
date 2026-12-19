//! Regression test for `RELOADFOLD`/`TWOADDR` mutating `TAILDUP`-shared
//! `self.insts[ix]` in place (`rust-compression` gzip truncation, 2026-12-19).
//!
//! `PLIRON_TAILDUP` replays `td_items[T]`, which stores shared `InstIndex`es
//! into `self.insts`, not cloned instructions. In `miniz_oxide::deflate::core::compress_block`:
//! - `block_lo` (`dist < 512`) reloads `dist` from a spill slot `S` and splices
//!   `block_t`'s `movzwl %r, %dst` (`Inst(ix)`).
//! - `PLIRON_X64_RELOADFOLD` rewrote `self.insts[ix]` in place to
//!   `movzwl off(%rsp), %dst`.
//! - `block_hi` (`dist >= 512`) computed `dist >> 8` in `%r` while keeping
//!   `dist` in `S`, and jumped to `block_t` — reading `dist` instead of
//!   `dist >> 8`!
//!
//! This test uses a 2-instruction `TAILDUP`-eligible block `block3` performing
//! `isub v31, v30` (guaranteeing distinct src/dst registers and `subq`, never
//! `leaq`). High register pressure keeps stack-arg `v11` on a spill slot:
//! `block1` reloads `v11` right before the spliced `block3`, while `block2`
//! passes `v11 >> 8` and keeps `v11` live in the spill slot for `block4`.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn compile_x64_vcode(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let triple: target_lexicon::Triple = "x86_64-unknown-linux-gnu".parse().unwrap();
    let isa = cranelift_codegen::isa::lookup(triple)
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

const RELOADFOLD_TAILDUP_CLIF: &str = r#"
function %f(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
    sig0 = ()
    fn0 = %ext sig0

block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: i64, v10: i64, v11: i64):
    v12 = iconst.i64 0
    v13 = icmp eq v0, v12
    brif v13, block4(v1, v10), block5

block5:
    v14 = iconst.i64 512
    v15 = icmp ult v0, v14
    brif v15, block1, block2

block1:
    call fn0()
    v16 = iadd v1, v2
    v17 = bxor v16, v0
    v18 = iadd v17, v3
    v19 = iadd v18, v4
    v20 = iadd v19, v5
    v21 = iadd v20, v6
    v22 = iadd v21, v7
    v23 = iadd v22, v8
    v24 = iadd v23, v9
    v25 = iadd v24, v10
    jump block3(v11, v25, v10)

block2:
    call fn0()
    v60 = iconst.i64 8
    v61 = ushr v11, v60
    v62 = isub v1, v2
    v63 = bor v62, v0
    v64 = iadd v63, v3
    v65 = iadd v64, v4
    v66 = iadd v65, v5
    v67 = iadd v66, v6
    v68 = iadd v67, v7
    v69 = iadd v68, v8
    v70 = iadd v69, v9
    v71 = iadd v70, v10
    jump block3(v61, v71, v10)

block3(v30: i64, v31: i64, v33: i64):
    v32 = isub v31, v30
    jump block4(v32, v33)

block4(v40: i64, v41: i64):
    v44 = iconst.i64 32
    v45 = bxor v40, v11
    v46 = ishl v0, v41
    v47 = bxor v45, v46
    v48 = ishl v1, v44
    v49 = bxor v47, v48
    v50 = ishl v2, v44
    v51 = bxor v49, v50
    v52 = ishl v3, v44
    v53 = bxor v51, v52
    v54 = ishl v4, v44
    v55 = bxor v53, v54
    v56 = ishl v5, v44
    v57 = bxor v55, v56
    v58 = bxor v57, v6
    v59 = bxor v58, v7
    v80 = bxor v59, v8
    v81 = bxor v80, v9
    v82 = bxor v81, v10
    return v82
}
"#;

#[test]
fn taildup_shared_inst_is_not_reloadfolded_into_rsp() {
    // SAFETY: test-local env vars matching repo test convention.
    unsafe {
        std::env::set_var("PLIRON_TAILDUP", "1");
        std::env::set_var("PLIRON_X64_RELOADFOLD", "1");
    }
    let vcode = compile_x64_vcode(RELOADFOLD_TAILDUP_CLIF);
    // Check specifically the TAILDUP-spliced predecessor (`; block1`) and the
    // shared source block (`; block3`).
    let mut cur_block = "";
    let mut saw_b1 = false;
    let mut saw_b3 = false;
    let mut bad = Vec::new();
    for line in vcode.lines() {
        let t = line.trim();
        if let Some((_, name)) = t.split_once("; ") {
            cur_block = name.trim();
            if cur_block == "block1" {
                saw_b1 = true;
            }
            if cur_block == "block3" {
                saw_b3 = true;
            }
            continue;
        }
        if (cur_block == "block1" || cur_block == "block3")
            && t.starts_with("subq")
            && t.contains("(%rsp)")
        {
            bad.push((cur_block, t));
        }
    }
    assert!(saw_b1 && saw_b3, "expected block1 and block3 in vcode:\n{vcode}");
    assert!(
        bad.is_empty(),
        "TAILDUP-shared subq was reload-folded to read (%rsp): {bad:?}\n\nfull vcode:\n{vcode}"
    );
}
