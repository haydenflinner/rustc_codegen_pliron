//! Regression test for `vendor/cranelift-codegen/src/machinst/vcode.rs`
//! `X64_RELOADFOLD` panicking with `no entry found for key` when the
//! backwards physical-register live-out worklist hits `event_cap` and falls
//! back to `reloadfold_liveout = None`.
//!
//! Previously, `reloadfold_edit_index` was only populated when
//! `reloadfold_liveout.is_some()`, while the per-block reload-folding loop
//! still ran its intra-block overwrite-only fallback and indexed
//! `reloadfold_edit_index[&(edit as *const Edit)]` on the first spill reload.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile_x64(clif: &str) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let triple = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa_builder = match cranelift_codegen::isa::lookup(triple) {
        Ok(b) => b,
        #[cfg(not(target_arch = "x86_64"))]
        Err(_) => return,
        #[cfg(target_arch = "x86_64")]
        Err(e) => panic!("x86_64 ISA unavailable on x86_64 host: {e}"),
    };
    let isa = isa_builder.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
}

/// Build a bidirectional ladder CFG (with no `brif` blockparams, so no
/// edge-split blocks) where `b_k` branches to `b_{k-1}` or `b_{k+1}` and
/// blocks `b1..b14` each read one distinct `f64` register (`r1..r14`).
/// Because `final_order` is `b1..b30` and the initial backwards worklist
/// visits `b30..b1` in reverse, `r14` arrives at `b15..b30` on wave 1,
/// `r13` on wave 2, ..., `r1` on wave 14 — exceeding the 8x `event_cap`
/// budget so `reloadfold_liveout` falls back to `None` while the exit block
/// still has a spill reload across a call.
fn build_probe_chain_clif() -> String {
    let n_f = 14usize;
    let n_i = 8usize;
    let n_regs = n_f + n_i;
    let n_blocks = 60usize;
    let mut s = String::new();
    s.push_str("function %f(i64, i64) -> f64 system_v {\n");
    s.push_str("    sig0 = (i64) -> f64 system_v\n");
    s.push_str("    fn0 = %ext sig0\n\n");
    s.push_str("block0(v0: i64, v1: i64):\n");
    for i in 0..n_f {
        s.push_str(&format!("    v{} = load.f64 notrap v1+{}\n", 10 + i, i * 8));
    }
    for i in 0..n_i {
        s.push_str(&format!(
            "    v{} = load.i64 notrap v1+{}\n",
            10 + n_f + i,
            (n_f + i) * 8
        ));
    }
    s.push_str("    jump block1\n\n");

    for b in 1..=n_blocks {
        let base = 100 + b * 10;
        let prev = if b > 1 { b - 1 } else { 999 };
        let next = if b < n_blocks { b + 1 } else { 999 };
        s.push_str(&format!("block{b}:\n"));
        if b <= n_regs {
            s.push_str(&format!("    store notrap v{}, v0\n", 10 + (b - 1)));
        }
        s.push_str(&format!("    v{base} = load.i64 notrap v0+{}\n", b * 8));
        s.push_str(&format!("    v{} = iconst.i64 0\n", base + 1));
        s.push_str(&format!("    v{} = icmp eq v{base}, v{}\n", base + 2, base + 1));
        s.push_str(&format!("    brif v{}, block{prev}, block{next}\n\n", base + 2));
    }

    s.push_str("block999:\n");
    s.push_str("    v9902 = call fn0(v0)\n");
    s.push_str("    store notrap v10, v0\n");
    s.push_str("    v9903 = fadd v9902, v11\n");
    s.push_str("    return v9903\n");
    s.push_str("}\n");
    s
}

#[test]
fn x64_reloadfold_survives_unconverged_liveout() {
    let clif = build_probe_chain_clif();
    compile_x64(&clif);
}
