//! Opt-in `Opcode::Undef` (`PLIRON_CLIF_UNDEF=1`) tests:
//! - reader round-trip and CSE opacity (`dgvn`/`lcse`)
//! - `diffcheck` flips `Opcode::Undef` with `stack_fill` on mismatch replay
//!   (no false positive when refined, still catches real miscompiles)
//! - x86-64 lowering emits zero-byte `GprUninitializedValue`/`XmmUninitializedValue`
//!   and `vcode.rs` elides `Edit::Move`s from uninit defs when `PLIRON_CLIF_UNDEF=1`

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::Opcode;
use pliron_clif_opt::diffcheck::{self, Config, Facts};

const ROUNDTRIP_SRC: &str = r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    v2 = undef.f64
    brif v0, block1(v1, v2), block2(v0)

block1(v3: i64, v4: f64):
    v5 = bitcast.i64 v4
    v6 = iadd v3, v5
    return v6

block2(v7: i64):
    return v7
}"#;

fn count_op(f: &cranelift_codegen::ir::Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

#[test]
fn reader_roundtrip_and_cse_opacity() {
    let mut f = cranelift_reader::parse_functions(ROUNDTRIP_SRC)
        .expect("parse undef.i64/undef.f64")
        .remove(0);
    assert_eq!(count_op(&f, Opcode::Undef), 2);
    let printed = f.display().to_string();
    assert!(printed.contains("undef.i64"), "printed:\n{printed}");
    assert!(printed.contains("undef.f64"), "printed:\n{printed}");
    let reparsed = cranelift_reader::parse_functions(&printed)
        .expect("reparse printed undef")
        .remove(0);
    assert_eq!(count_op(&reparsed, Opcode::Undef), 2);

    // Multiple same-type `undef` ops must not be CSE'd together by dgvn/lcse.
    let src = r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    v2 = undef.i64
    v3 = iadd v1, v2
    brif v0, block1(v3), block2(v0)
block1(v4: i64):
    return v4
block2(v5: i64):
    return v5
}"#;
    f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    assert_eq!(count_op(&f, Opcode::Undef), 2);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    pliron_clif_opt::clifpeep::dgvn(&mut f, &dt);
    assert_eq!(count_op(&f, Opcode::Undef), 2, "dgvn merged undef:\n{}", f.display());
    pliron_clif_opt::clifpeep::lcse(&mut f);
    assert_eq!(count_op(&f, Opcode::Undef), 2, "lcse merged undef:\n{}", f.display());
}

#[test]
fn diffcheck_flips_undef_and_still_catches_real_bug() {
    let before_ok = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    jump block1(v1)
block1(v2: i64):
    return v2
}"#,
    )
    .unwrap()
    .remove(0);
    let after_ok = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = iconst.i64 42
    jump block1(v1)
block1(v2: i64):
    return v2
}"#,
    )
    .unwrap()
    .remove(0);
    let cfg = Config {
        trials: 4,
        fuel: 100_000,
        seed: 1,
    };
    let sum = diffcheck::check(&before_ok, &after_ok, &Facts::default(), &cfg)
        .expect("refining Opcode::Undef to 42 must not be flagged as a miscompile");
    assert_eq!(sum.compared, 0);
    assert_eq!(sum.inconclusive, 4);

    // Same for float `undef.f64`.
    let before_f = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> f64 fast {
block0(v0: i64):
    v1 = undef.f64
    jump block1(v1)
block1(v2: f64):
    return v2
}"#,
    )
    .unwrap()
    .remove(0);
    let after_f = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> f64 fast {
block0(v0: i64):
    v1 = f64const 0x1.0p0
    jump block1(v1)
block1(v2: f64):
    return v2
}"#,
    )
    .unwrap()
    .remove(0);
    let sum_f = diffcheck::check(&before_f, &after_f, &Facts::default(), &cfg)
        .expect("refining Opcode::Undef f64 must not be flagged as a miscompile");
    assert_eq!(sum_f.inconclusive, 4);

    // A real bug in a non-undef return must still be caught even when an
    // `undef.i64` is present in the function.
    let before_bad = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    jump block1(v1, v3)
block1(v4: i64, v5: i64):
    return v5
}"#,
    )
    .unwrap()
    .remove(0);
    let after_bad = cranelift_reader::parse_functions(
        r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    v2 = iconst.i64 2
    v3 = iadd v0, v2
    jump block1(v1, v3)
block1(v4: i64, v5: i64):
    return v5
}"#,
    )
    .unwrap()
    .remove(0);
    assert!(
        diffcheck::check(&before_bad, &after_bad, &Facts::default(), &cfg).is_err(),
        "real miscompile alongside Opcode::Undef must still fail diffcheck"
    );
}

#[test]
fn materialize_non_edge_undefs_folds_direct_and_all_undef_param() {
    // Mirrors `httparse::Response`: `v1 = undef.i64` flows onto a `jump` edge
    // into `block1(v2)`, where `v2` is passed to `band(v2, -256) | 6` and also
    // forwarded along another edge `block2(v2)`. `materialize_non_edge_undefs`
    // must rewrite the non-edge `band` operand (and direct `band(v1, -256)`)
    // to `iconst 0`, while keeping `undef` on `jump`/`brif` destination edges.
    let src = r#"function u0:0(i64) -> i64 fast {
block0(v0: i64):
    v1 = undef.i64
    v10 = iconst.i64 -256
    v11 = band v1, v10
    v12 = iconst.i64 2
    v13 = bor v11, v12
    brif v0, block1(v1), block3(v13)

block1(v2: i64):
    v20 = iconst.i64 -256
    v21 = band v2, v20
    v22 = iconst.i64 6
    v23 = bor v21, v22
    brif v0, block2(v2), block3(v23)

block2(v3: i64):
    return v3

block3(v4: i64):
    return v4
}"#;
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let n = pliron_clif_opt::undefphi::materialize_non_edge_undefs(&mut f);
    assert_eq!(n, 3, "expected 3 non-edge undef uses materialized:\n{}", f.display());
    let printed = f.display().to_string();
    // Both `band` ops and `return v3` must now reference zero constants, not v1/v2/v3.
    assert!(!printed.contains("band v1,"), "direct band kept undef:\n{printed}");
    assert!(!printed.contains("band v2,"), "param band kept undef:\n{printed}");
    assert!(!printed.contains("return v3"), "param return kept undef:\n{printed}");
    // Edge args to `block1` and `block2` must stay intact for `uninit_elide`.
    assert!(printed.contains("block1(v1)"), "edge arg lost:\n{printed}");
    assert!(printed.contains("block2(v2)"), "chained edge arg lost:\n{printed}");
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use std::process::Command;

    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::settings::{self, Configurable};

    const UNDEF_EDGE_CLIF: &str = r#"
function u0:0(i64) -> i64 {
block0(v0: i64):
    v1 = undef.i64
    v2 = undef.i64
    v3 = undef.f64
    v4 = undef.f64
    jump block1(v0, v1, v2, v3, v4)

block1(v5: i64, v6: i64, v7: i64, v8: f64, v9: f64):
    v10 = load.i64 notrap v5+0
    v11 = icmp eq v10, v5
    brif v11, block2, block3

block2:
    v20 = load.i64 notrap v5+8
    v21 = load.i64 notrap v5+16
    v22 = load.f64 notrap v5+24
    v23 = load.f64 notrap v5+32
    jump block1(v20, v20, v21, v22, v23)

block3:
    v30 = iadd v6, v7
    v31 = fadd v8, v9
    v32 = bitcast.i64 v31
    v33 = iadd v30, v32
    return v33
}
"#;

    const ZERO_EDGE_CLIF: &str = r#"
function u0:0(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 0
    v3 = f64const 0.0
    v4 = f64const 0.0
    jump block1(v0, v1, v2, v3, v4)

block1(v5: i64, v6: i64, v7: i64, v8: f64, v9: f64):
    v10 = load.i64 notrap v5+0
    v11 = icmp eq v10, v5
    brif v11, block2, block3

block2:
    v20 = load.i64 notrap v5+8
    v21 = load.i64 notrap v5+16
    v22 = load.f64 notrap v5+24
    v23 = load.f64 notrap v5+32
    jump block1(v20, v20, v21, v22, v23)

block3:
    v30 = iadd v6, v7
    v31 = fadd v8, v9
    v32 = bitcast.i64 v31
    v33 = iadd v30, v32
    return v33
}
"#;

    fn compile(clif: &str) -> (usize, String) {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
            .unwrap()
            .finish(settings::Flags::new(b))
            .unwrap();
        let f = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        let cc = ctx.compiled_code().unwrap();
        (cc.code_buffer().len(), cc.vcode.clone().unwrap())
    }

    fn count_block0_zeros(dis: &str) -> usize {
        let mut in_b0 = false;
        let mut n = 0;
        for l in dis.lines() {
            let t = l.trim();
            if t.starts_with("block0:") {
                in_b0 = true;
                continue;
            }
            if t.starts_with("block") && t.ends_with(':') {
                in_b0 = false;
            }
            if in_b0 {
                let m = t.split_whitespace().next().unwrap_or("");
                if matches!(
                    m,
                    "gpr_zero" | "xmm_zero" | "xorl" | "xorq" | "xorps" | "xorpd" | "pxor"
                ) {
                    n += 1;
                }
            }
        }
        n
    }

    fn run_sub(name: &str, val: &str) -> (bool, String) {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .arg("--exact")
            .arg(name)
            .arg("--nocapture")
            .env("PLIRON_CLIF_UNDEF_CHILD", "1")
            .env("PLIRON_CLIF_UNDEF", val)
            .output()
            .unwrap();
        let s = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), s)
    }

    #[test]
    fn x64_undef_edge_emits_no_zeros() {
        if std::env::var_os("PLIRON_CLIF_UNDEF_CHILD").is_none() {
            let (ok, out) = run_sub("x64::x64_undef_edge_emits_no_zeros", "1");
            assert!(ok, "child failed:\n{out}");
            return;
        }
        let (ulen, udis) = compile(UNDEF_EDGE_CLIF);
        let (zlen, zdis) = compile(ZERO_EDGE_CLIF);
        let uz = count_block0_zeros(&udis);
        let zz = count_block0_zeros(&zdis);
        assert_eq!(uz, 0, "expected 0 block0 zeros for undef edges:\n{udis}");
        assert!(zz >= 2, "expected >=2 block0 zeros for zero edges:\n{zdis}");
        assert!(ulen < zlen, "expected undef ({ulen} B) < zero ({zlen} B)");
    }

    #[test]
    fn x64_undef_edge_elides_uninit_move() {
        if std::env::var_os("PLIRON_CLIF_UNDEF_CHILD").is_none() {
            let (ok1, out1) = run_sub("x64::x64_undef_edge_elides_uninit_move", "1");
            assert!(ok1, "child PLIRON_CLIF_UNDEF=1 failed:\n{out1}");
            return;
        }
        let (len, dis) = compile(UNDEF_EDGE_CLIF);
        let b0_moves = dis
            .lines()
            .skip_while(|l| !l.trim().starts_with("block0:"))
            .skip(1)
            .take_while(|l| !l.trim().starts_with("block"))
            .filter(|l| {
                let m = l.split_whitespace().next().unwrap_or("");
                matches!(m, "movq" | "movdqa" | "movapd" | "movsd")
            })
            .count();
        assert_eq!(
            b0_moves, 0,
            "expected no block0 moves from uninit defs (len={len}):\n{dis}"
        );
    }

    /// Regression test for the `vcode.rs` `alt_zero` / `uninit_elide` bug:
    /// when `zero_flags` rewrites `movl r, 0` into `xor r, r` (`alt_zero`),
    /// `uninit_elide` must clear `r`'s stale uninit bit before subsequent
    /// `Edit::Move`s read `r` (otherwise a real `0` store to a stack slot is
    /// silently dropped, as happened to `Row::visit_map`'s `lat.disc` under
    /// `PLIRON_CLIF_UNDEF=1 PLIRON_CLIF_UNDEF_SEAL=1`).
    #[test]
    fn x64_alt_zero_clears_uninit_for_subsequent_store() {
        if std::env::var_os("PLIRON_CLIF_UNDEF_CHILD").is_none() {
            let (ok, out) = run_sub("x64::x64_alt_zero_clears_uninit_for_subsequent_store", "1");
            assert!(ok, "child failed:\n{out}");
            return;
        }
        // Pressure GPRs with 16 live `i64` values across `block0 -> block1`
        // so `regalloc2` assigns `undef.i64` and `iconst.i64 0` to overlapping
        // GPRs and spills the real `0` via `Edit::Move` after `alt_zero`.
        const SRC: &str = r#"
function u0:0(i64) -> i64 {
block0(v0: i64):
    v1 = undef.i64
    v2 = iconst.i64 0
    v3 = load.i64 notrap v0+0
    v4 = load.i64 notrap v0+8
    v5 = load.i64 notrap v0+16
    v6 = load.i64 notrap v0+24
    v7 = load.i64 notrap v0+32
    v8 = load.i64 notrap v0+40
    v9 = load.i64 notrap v0+48
    v10 = load.i64 notrap v0+56
    v11 = load.i64 notrap v0+64
    v12 = load.i64 notrap v0+72
    v13 = load.i64 notrap v0+80
    v14 = load.i64 notrap v0+88
    v15 = load.i64 notrap v0+96
    v16 = load.i64 notrap v0+104
    v17 = load.i64 notrap v0+112
    jump block1(v1, v2, v3, v4, v5, v6, v7, v8, v9, v10, v11, v12, v13, v14, v15, v16, v17)
block1(
    v20: i64, v21: i64, v22: i64, v23: i64, v24: i64,
    v25: i64, v26: i64, v27: i64, v28: i64, v29: i64,
    v30: i64, v31: i64, v32: i64, v33: i64, v34: i64,
    v35: i64, v36: i64
):
    store.i64 v21, v0+0
    v40 = iadd v20, v21
    v41 = iadd v22, v23
    v42 = iadd v24, v25
    v43 = iadd v26, v27
    v44 = iadd v28, v29
    v45 = iadd v30, v31
    v46 = iadd v32, v33
    v47 = iadd v34, v35
    v48 = iadd v36, v40
    v49 = iadd v41, v42
    v50 = iadd v43, v44
    v51 = iadd v45, v46
    v52 = iadd v47, v48
    v53 = iadd v49, v50
    v54 = iadd v51, v52
    v55 = iadd v53, v54
    return v55
}
"#;
        let (_len, dis) = compile(SRC);
        // `v21` (the real `0`) must either be explicitly zeroed in `block0`
        // (`gpr_zero`/`xorl`/`movl`) or folded into `movq $0x0, (%rdi)` in
        // `block1` — never silently dropped.
        let has_zero = dis
            .lines()
            .skip_while(|l| !l.trim().starts_with("block0:"))
            .take_while(|l| !l.trim().starts_with("block1:"))
            .any(|l| {
                let m = l.trim().split_whitespace().next().unwrap_or("");
                matches!(m, "gpr_zero" | "xorl" | "movl")
            })
            || dis.contains("movq $0x0, (%rdi)");
        assert!(has_zero, "expected real zero for v21 (never dropped):\n{dis}");
        assert!(
            dis.contains("movq") && dis.contains("(%rdi)"),
            "expected store of v21 in block1:\n{dis}"
        );
    }
}
