//! Wave 3 tokio x86-64 transforms (9 general passes):
//! - `PLIRON_UNINITCOPY_EARLY`: run `uninitcopy0` before `slotprom` so
//!   unwritten stack-slot copies are erased before promotion turns them into
//!   loop-carried `iconst 0` block params.
//! - `PLIRON_SLOT_SPLITBYTE`: decompose mixed-width scalar integer accesses on
//!   small (2..=8 B) call-free `ExplicitSlot`s into uniform `i8` accesses
//!   before `slotprom` promotes every byte.
//! - `PLIRON_EDGEARG_EQ`: propagate `brif` edge equalities and `k == 0`
//!   additive identities into edge args so `sameargs`/`webmerge` collapse
//!   redundant merge params.
//! - `PLIRON_DSE_COV_MERGE`: coalesce adjacent/overlapping ranges in
//!   `Demands::cov` (with interval intersection at merges) so consecutive
//!   narrow stores cover an earlier wider store.
//! - `PLIRON_X64_CAS_FLAGS`: track `lock cmpxchg` ZF flag state and elide a
//!   redundant following `cmp`/`test` when only ZF is read (keeping signed
//!   branches intact).
//! - `PLIRON_X64_ATOMIC_SUB_IMM`: fold constant `atomic_rmw Sub` into
//!   negative-immediate `lock xadd` instead of `mov; neg; lock xadd`.
//! - `PLIRON_X64_ATOMFREE`: treat single-insn x86-64 `lock_*`/`xchg` as
//!   frame-free for shrink-wrapping.
//! - `PLIRON_X64_ATOMIC_AMODE`: treat `AtomicCas`/`AtomicRmw` address operand
//!   as an amode use for x86-64 `value_reg_use` so `iadd(base, imm32)` folds
//!   into the atomic instruction's displacement.
//! - `PLIRON_SHRINKWRAP_PREHEAD`: split outside entry edges of a closed
//!   loop-header save block into a dedicated preheader so early-exit fast
//!   paths before a call loop shrink-wrap cleanly.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::Function;
use pliron_clif_opt::target::Target;
use pliron_clif_opt::{clifpeep, dse, pipeline, slotprom, uninitcopy};
use rustc_hash::{FxHashMap, FxHashSet};

fn run_child(test_name: &str, child_var: &str, envs: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--exact").arg(test_name).env(child_var, "1");
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{test_name} ({envs:?}) failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn verify(f: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(f, &flags) {
        panic!("verifier failed: {e}\n{}", f.display());
    }
}

const UNINIT_COPY_LOOP_CLIF: &str = "
function %uninit_copy_loop(i64, i64) -> i64 system_v {
    ss0 = explicit_slot 16, align = 8
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    v4 = iconst.i64 0
    jump block1(v4)
block1(v5: i64):
    v6 = load.i64 notrap v2+8
    store.i64 notrap v6, v1
    v7 = iconst.i64 1
    v8 = iadd v5, v7
    v9 = icmp ult v8, v0
    brif v9, block1(v8), block2
block2:
    return v0
}
";

#[test]
fn uninitcopy_early_honors_knob() {
    if std::env::var_os("WAVE3_CHILD_UNINIT").is_some() {
        let on = std::env::var("PLIRON_UNINITCOPY_EARLY").as_deref() == Ok("1");
        let mut f: Function = cranelift_reader::parse_functions(UNINIT_COPY_LOOP_CLIF)
            .unwrap()
            .remove(0);
        let cfg = ControlFlowGraph::with_function(&f);
        if on {
            // Mirror pipeline order: uninitcopy0 before slotprom.
            let _ = uninitcopy::run(&mut f, &cfg);
        }
        let _ = slotprom::run(&mut f, &cfg, &FxHashMap::default(), false, &FxHashMap::default(), &Target::x86_64());
        verify(&f);
        let b1 = f.layout.blocks().nth(1).unwrap();
        let nparams = f.dfg.num_block_params(b1);
        if on {
            assert_eq!(nparams, 1, "uninitcopy before slotprom must leave 1 loop param:\n{}", f.display());
        } else {
            assert!(nparams > 1, "without uninitcopy_early/nowrite, slotprom adds params:\n{}", f.display());
        }
        return;
    }
    run_child(
        "uninitcopy_early_honors_knob",
        "WAVE3_CHILD_UNINIT",
        &[("PLIRON_UNINITCOPY_EARLY", "0")],
    );
    run_child(
        "uninitcopy_early_honors_knob",
        "WAVE3_CHILD_UNINIT",
        &[("PLIRON_UNINITCOPY_EARLY", "1")],
    );
}

const MIXED_POLL_SLOT_CLIF: &str = "
function %mixed_poll_slot(i8, i8) -> i8 system_v {
    ss0 = explicit_slot 4, align = 4
block0(v0: i8, v1: i8):
    v2 = stack_addr.i64 ss0
    v3 = iconst.i8 0
    store.i8 notrap v3, v2
    store.i8 notrap v0, v2+1
    store.i8 notrap v1, v2+2
    v4 = load.i32 notrap v2
    v5 = ireduce.i8 v4
    return v5
}
";

const BIG_ENDIAN_MIXED_CLIF: &str = "
function %be_mixed(i8) -> i32 system_v {
    ss0 = explicit_slot 4, align = 4
block0(v0: i8):
    v1 = stack_addr.i64 ss0
    store.i8 notrap v0, v1
    v2 = load.i32 notrap big v1
    return v2
}
";

#[test]
fn slot_splitbyte_honors_knob_and_guards_big_endian() {
    if std::env::var_os("WAVE3_CHILD_SPLITBYTE").is_some() {
        let on = std::env::var("PLIRON_SLOT_SPLITBYTE").as_deref() == Ok("1");
        let mut f: Function = cranelift_reader::parse_functions(MIXED_POLL_SLOT_CLIF)
            .unwrap()
            .remove(0);
        let cfg = ControlFlowGraph::with_function(&f);
        let _ = slotprom::run(&mut f, &cfg, &FxHashMap::default(), false, &FxHashMap::default(), &Target::x86_64());
        verify(&f);
        let s = f.display().to_string();
        if on {
            assert!(!s.contains("load.i32") && !s.contains("store.i8"), "splitbyte must promote all mixed accesses:\n{s}");
            // Soundness guard: big-endian wide load must NOT be split with little-endian shifts.
            let mut fbe: Function = cranelift_reader::parse_functions(BIG_ENDIAN_MIXED_CLIF)
                .unwrap()
                .remove(0);
            let cfg_be = ControlFlowGraph::with_function(&fbe);
            let _ = slotprom::run(&mut fbe, &cfg_be, &FxHashMap::default(), false, &FxHashMap::default(), &Target::x86_64());
            verify(&fbe);
            assert!(fbe.display().to_string().contains("load.i32"), "big-endian load must stay unsplit:\n{}", fbe.display());
        } else {
            assert!(s.contains("load.i32"), "without splitbyte, mixed load.i32 stays:\n{s}");
        }
        return;
    }
    run_child("slot_splitbyte_honors_knob_and_guards_big_endian", "WAVE3_CHILD_SPLITBYTE", &[("PLIRON_SLOT_SPLITBYTE", "0")]);
    run_child("slot_splitbyte_honors_knob_and_guards_big_endian", "WAVE3_CHILD_SPLITBYTE", &[("PLIRON_SLOT_SPLITBYTE", "1")]);
}

const DRAIN_EDGEARG_CLIF: &str = "
function %drain_edgearg(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 4
    v3 = ishl v1, v2
    v4 = iconst.i64 0
    v5 = icmp eq v3, v4
    v6 = iadd v3, v0
    v7 = iconst.i64 16
    brif v5, block3(v0), block1(v0)
block1(v10: i64):
    v11 = iadd v10, v7
    v12 = icmp ne v11, v6
    brif v12, block1(v11), block3(v11)
block3(v20: i64):
    v21 = isub v6, v20
    return v21
}
";

#[test]
fn edgearg_eq_honors_knob() {
    if std::env::var_os("WAVE3_CHILD_EDGEARG").is_some() {
        let on = std::env::var("PLIRON_EDGEARG_EQ").as_deref() == Ok("1");
        let mut f: Function = cranelift_reader::parse_functions(DRAIN_EDGEARG_CLIF)
            .unwrap()
            .remove(0);
        let _ = clifpeep::sameargs(&mut f);
        verify(&f);
        let b3 = f.layout.blocks().nth(2).unwrap();
        let nparams = f.dfg.num_block_params(b3);
        if on {
            assert_eq!(nparams, 0, "edgearg_eq must collapse block3 param:\n{}", f.display());
        } else {
            assert_eq!(nparams, 1, "without edgearg_eq, block3 keeps its param:\n{}", f.display());
        }
        return;
    }
    run_child("edgearg_eq_honors_knob", "WAVE3_CHILD_EDGEARG", &[("PLIRON_EDGEARG_EQ", "0")]);
    run_child("edgearg_eq_honors_knob", "WAVE3_CHILD_EDGEARG", &[("PLIRON_EDGEARG_EQ", "1")]);
}

const DSE_WIDE_OVERWRITE_CLIF: &str = "
function %wide_overwrite(i64, i64, i64) system_v {
    const0 = 0x00000000000000000000000000000000
block0(v0: i64, v1: i64, v2: i64):
    v3 = vconst.i8x16 const0
    store notrap v3, v0
    store.i64 notrap v1, v0
    store.i64 notrap v2, v0+8
    return
}
";

const DSE_PARTIAL_ONLY_CLIF: &str = "
function %partial_only(i64, i64) system_v {
    const0 = 0x00000000000000000000000000000000
block0(v0: i64, v1: i64):
    v2 = vconst.i8x16 const0
    store notrap v2, v0
    store.i64 notrap v1, v0
    return
}
";

#[test]
fn dse_cov_merge_honors_knob_and_keeps_partial() {
    if std::env::var_os("WAVE3_CHILD_DSECOV").is_some() {
        let on = std::env::var("PLIRON_DSE_COV_MERGE").as_deref() == Ok("1");
        let mut f: Function = cranelift_reader::parse_functions(DSE_WIDE_OVERWRITE_CLIF)
            .unwrap()
            .remove(0);
        let mut an = pipeline::Analysis::default();
        let k = dse::run(
            &mut f,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &mut an,
            "dse",
            "wide_overwrite",
        );
        verify(&f);
        if on {
            assert_eq!(k, 1, "cov_merge must kill the overwritten 16B store:\n{}", f.display());
            // Soundness guard: overwriting only bytes 0..8 must keep the 16B store.
            let mut fp: Function = cranelift_reader::parse_functions(DSE_PARTIAL_ONLY_CLIF)
                .unwrap()
                .remove(0);
            let mut an_p = pipeline::Analysis::default();
            let kp = dse::run(
                &mut fp,
                &FxHashSet::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &mut an_p,
                "dse",
                "partial_only",
            );
            verify(&fp);
            assert_eq!(kp, 0, "partial 8B overwrite must NOT kill 16B store:\n{}", fp.display());
        } else {
            assert_eq!(k, 0, "without cov_merge, 16B store stays:\n{}", f.display());
        }
        return;
    }
    run_child("dse_cov_merge_honors_knob_and_keeps_partial", "WAVE3_CHILD_DSECOV", &[("PLIRON_DSE_COV_MERGE", "0")]);
    run_child("dse_cov_merge_honors_knob_and_keeps_partial", "WAVE3_CHILD_DSECOV", &[("PLIRON_DSE_COV_MERGE", "1")]);
}

#[test]
fn pipeline_keeps_uninitcopy0_step_registered() {
    assert!(pipeline::DEFAULT.iter().any(|s| s.name == "uninitcopy0"));
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use super::run_child;
    use cranelift_codegen::Context;
    use cranelift_codegen::control::ControlPlane;
    use cranelift_codegen::ir::Function;
    use cranelift_codegen::settings::{self, Configurable};
    use std::str::FromStr;

    fn compile_vcode(clif: &str) -> String {
        let mut b = settings::builder();
        b.set("opt_level", "speed").unwrap();
        let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
        let isa = cranelift_codegen::isa::lookup(t)
            .unwrap()
            .finish(settings::Flags::new(b))
            .unwrap();
        let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
        ctx.compiled_code().unwrap().vcode.clone().unwrap()
    }

    const CAS_EQ_CLIF: &str = "
function %cas_eq(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = atomic_cas.i64 notrap v0, v2, v1
    v4 = icmp eq v3, v2
    brif v4, block1, block2
block1:
    v5 = iconst.i64 1
    return v5
block2:
    return v3
}
";

    const CAS_SLT_CLIF: &str = "
function %cas_slt(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = atomic_cas.i64 notrap v0, v1, v2
    v4 = icmp slt v3, v1
    brif v4, block1, block2
block1:
    v5 = iconst.i64 1
    return v5
block2:
    return v3
}
";

    #[test]
    fn cas_flags_honors_knob_and_guards_signed_cmp() {
        if std::env::var_os("WAVE3_CHILD_CAS").is_some() {
            let on = std::env::var("PLIRON_X64_CAS_FLAGS").as_deref() == Ok("1");
            let vc = compile_vcode(CAS_EQ_CLIF);
            let after_cas = vc.split("cmpxchg").nth(1).unwrap_or("");
            let first_blk = after_cas.split("block1:").next().unwrap_or(after_cas);
            let has_cmp_or_test = first_blk.contains("testq") || first_blk.contains("cmpq");
            if on {
                assert!(!has_cmp_or_test, "expected cas_flags to elide cmp/test:\n{vc}");
                // Soundness guard: signed `<` reads SF/OF, so `cmpq` must stay!
                let vcs = compile_vcode(CAS_SLT_CLIF);
                let after_s = vcs.split("cmpxchg").nth(1).unwrap_or("");
                let first_s = after_s.split("block1:").next().unwrap_or(after_s);
                assert!(first_s.contains("cmpq"), "signed cmp after cmpxchg must NOT be elided:\n{vcs}");
            } else {
                assert!(has_cmp_or_test, "expected cmp/test when cas_flags=0:\n{vc}");
            }
            return;
        }
        run_child("x64::cas_flags_honors_knob_and_guards_signed_cmp", "WAVE3_CHILD_CAS", &[("PLIRON_X64_CAS_FLAGS", "0")]);
        run_child("x64::cas_flags_honors_knob_and_guards_signed_cmp", "WAVE3_CHILD_CAS", &[("PLIRON_X64_CAS_FLAGS", "1")]);
    }

    const ATOMIC_SUB_CLIF: &str = "
function %atomic_sub(i64) -> i64 system_v {
block0(v0: i64):
    v1 = iconst.i64 64
    v2 = atomic_rmw.i64 notrap sub v0, v1
    return v2
}
";

    const ATOMIC_SUB_I32_CLIF: &str = "
function %atomic_sub_i32(i64) -> i32 system_v {
block0(v0: i64):
    v1 = iconst.i32 0x3fff_ffff
    v2 = atomic_rmw.i32 notrap sub v0, v1
    return v2
}
";

    #[test]
    fn atomic_sub_imm_honors_knob() {
        if std::env::var_os("WAVE3_CHILD_SUBIMM").is_some() {
            let on = std::env::var("PLIRON_X64_ATOMIC_SUB_IMM").as_deref() == Ok("1");
            let vc = compile_vcode(ATOMIC_SUB_CLIF);
            let vc32 = compile_vcode(ATOMIC_SUB_I32_CLIF);
            if on {
                assert!(!vc.contains("negq"), "expected no negq with atomic_sub_imm=1:\n{vc}");
                assert!(vc.contains("xaddq"), "expected lock xaddq:\n{vc}");
                assert!(!vc32.contains("negl"), "expected no negl on i32 with atomic_sub_imm=1:\n{vc32}");
                assert!(vc32.contains("xaddl"), "expected lock xaddl:\n{vc32}");
            } else {
                assert!(vc.contains("negq"), "expected negq when atomic_sub_imm=0:\n{vc}");
                assert!(vc32.contains("negl"), "expected negl when atomic_sub_imm=0:\n{vc32}");
            }
            return;
        }
        run_child("x64::atomic_sub_imm_honors_knob", "WAVE3_CHILD_SUBIMM", &[("PLIRON_X64_ATOMIC_SUB_IMM", "0")]);
        run_child("x64::atomic_sub_imm_honors_knob", "WAVE3_CHILD_SUBIMM", &[("PLIRON_X64_ATOMIC_SUB_IMM", "1")]);
    }

    const ATOMIC_AMODE_CLIF: &str = "
function %atomic_amode(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 16
    v3 = iadd v0, v2
    v4 = iconst.i64 0
    v5 = atomic_cas.i64 notrap v3, v4, v1
    return v5
}
";

    #[test]
    fn atomic_amode_honors_knob() {
        if std::env::var_os("WAVE3_CHILD_AAMODE").is_some() {
            let on = std::env::var("PLIRON_X64_ATOMIC_AMODE").as_deref() == Ok("1");
            let vc = compile_vcode(ATOMIC_AMODE_CLIF);
            if on {
                assert!(!vc.contains("leaq"), "expected disp folded into cmpxchg without leaq:\n{vc}");
                assert!(vc.contains("0x10(") || vc.contains("16("), "expected 0x10(%reg) amode in cmpxchg:\n{vc}");
            } else {
                assert!(vc.contains("leaq"), "expected leaq when atomic_amode=0:\n{vc}");
            }
            return;
        }
        run_child("x64::atomic_amode_honors_knob", "WAVE3_CHILD_AAMODE", &[("PLIRON_X64_ATOMIC_AMODE", "0")]);
        run_child("x64::atomic_amode_honors_knob", "WAVE3_CHILD_AAMODE", &[("PLIRON_X64_ATOMIC_AMODE", "1")]);
    }

    const ATOMFREE_CLIF: &str = "
function %atomfree_sw(i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = colocated u0:1 sig0
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = atomic_rmw.i64 notrap add v0, v2
    v4 = iconst.i64 0
    v5 = icmp eq v3, v4
    brif v5, block1, block2
block1:
    return v3
block2:
    v6 = call fn0(v1)
    v7 = iadd v6, v1
    return v7
}
";

    #[test]
    fn atomfree_honors_knob() {
        if std::env::var_os("WAVE3_CHILD_ATOMFREE").is_some() {
            let on = std::env::var("PLIRON_X64_ATOMFREE").as_deref() == Ok("1");
            let vc = compile_vcode(ATOMFREE_CLIF);
            let b0 = vc.split("block1:").next().unwrap_or(&vc);
            if on {
                assert!(!b0.contains("pushq"), "expected pushq shrink-wrapped out of block0:\n{vc}");
            } else {
                assert!(b0.contains("pushq"), "expected pushq in block0 when atomfree=0:\n{vc}");
            }
            return;
        }
        run_child("x64::atomfree_honors_knob", "WAVE3_CHILD_ATOMFREE", &[("PLIRON_X64_ATOMFREE", "0")]);
        run_child("x64::atomfree_honors_knob", "WAVE3_CHILD_ATOMFREE", &[("PLIRON_X64_ATOMFREE", "1")]);
    }

    const SW_PREHEAD_CLIF: &str = "
function %sw_prehead(i64, i64) system_v {
    sig0 = (i64) system_v
    fn0 = colocated u0:1 sig0
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = icmp eq v1, v2
    v4 = iconst.i64 1
    brif v3, block2, block1(v2)
block1(v10: i64):
    call fn0(v0)
    v11 = iadd v10, v4
    v12 = icmp ne v11, v1
    brif v12, block1(v11), block2
block2:
    return
}
";

    #[test]
    fn shrinkwrap_prehead_honors_knob() {
        if std::env::var_os("WAVE3_CHILD_PREHEAD").is_some() {
            let on = std::env::var("PLIRON_SHRINKWRAP_PREHEAD").as_deref() == Ok("1");
            let vc = compile_vcode(SW_PREHEAD_CLIF);
            let b0 = vc.split("block1:").next().unwrap_or(&vc);
            if on {
                assert!(!b0.contains("pushq"), "expected pushq moved out of block0 into preheader:\n{vc}");
            } else {
                assert!(b0.contains("pushq"), "expected pushq in block0 when prehead=0:\n{vc}");
            }
            return;
        }
        run_child("x64::shrinkwrap_prehead_honors_knob", "WAVE3_CHILD_PREHEAD", &[("PLIRON_SHRINKWRAP_PREHEAD", "0")]);
        run_child("x64::shrinkwrap_prehead_honors_knob", "WAVE3_CHILD_PREHEAD", &[("PLIRON_SHRINKWRAP_PREHEAD", "1")]);
    }
}
