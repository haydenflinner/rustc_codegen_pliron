//! `.clif` filetests: each file under `filetests/` names a pass via
//! `; test <pass>` and asserts on the post-pass text:
//!
//!   ; test webmerge
//!   ; check: block1(v0: i64)
//!   ; check-not: block1(v0: i64, v1: i64)
//!   ; diffcheck
//!
//! Every file is `verify_function`-checked after the pass runs.
//! `diffcheck` additionally differential-interprets the before/after
//! functions — opt in only for tests whose inputs avoid UB (loads from
//! pointers, division, etc. can make the checker flag valid rewrites).

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Flags};
use pliron_clif_opt::clifpeep;
use pliron_clif_opt::diffcheck::{Config as DcConfig, Facts as DcFacts, check as diffcheck};
use pliron_clif_opt::{celim, commute, edgefwd, paramsink, rangefold};
use std::path::{Path, PathBuf};

type Pass = fn(&mut Function) -> usize;

fn pass(name: &str) -> Pass {
    match name {
        "bcheck" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::bcheck::run(f, &mut an, "filetest", true)
        },
        "armmerge" => pliron_clif_opt::armmerge::run,
        "bittab" => pliron_clif_opt::bittab::run,
        "brif_fold" => clifpeep::brif_fold,
        "celim" => celim::run,
        "coldargs" => |f| clifpeep::coldargs(f, false),
        "coldargs_copy" => |f| clifpeep::coldargs(f, true),
        "coldedges" => clifpeep::coldedges,
        "coldrets" => |f| {
            let cfg = ControlFlowGraph::with_function(f);
            let dt = DominatorTree::with_function(f, &cfg);
            clifpeep::coldrets(f, &cfg, &dt)
        },
        "commute" => commute::run,
        "const_sweep" => clifpeep::const_sweep,
        "cparm" => |f| clifpeep::cparm(f).0,
        "dgvn" => |f| {
            let cfg = ControlFlowGraph::with_function(f);
            let dt = DominatorTree::with_function(f, &cfg);
            clifpeep::dgvn(f, &dt)
        },
        "edgefwd" => |f| edgefwd::run(f, &mut Vec::new()),
        "esplit" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::esplit::run(f, &mut an)
        },
        "vrp" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::vrp::run(f, &mut an)
        },
        "ivexit" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::scev::exit_values(f, &mut an)
        },
        "ivrefold" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::ivrefold::run(f, &mut an, true).0
        },
        "looprot" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            let mut derived = pliron_clif_opt::vmap::VMap::default();
            pliron_clif_opt::looprot::run_with(
                f,
                &mut an,
                &mut derived,
                false,
                &rustc_hash::FxHashMap::default(),
            )
        },
        "looprot_sink" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            let mut derived = pliron_clif_opt::vmap::VMap::default();
            pliron_clif_opt::looprot::run_with(
                f,
                &mut an,
                &mut derived,
                true,
                &rustc_hash::FxHashMap::default(),
            )
        },
        "brhint" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::brhint::run(f, &mut an);
            // Report the hints as a count so `check` lines can test them.
            f.layout.blocks().filter(|&b| f.layout.unlikely_arm(b).is_some()).count()
        },
        "taildup" => |f| {
            pliron_clif_opt::taildup::run_opts(
                f,
                &rustc_hash::FxHashMap::default(),
                pliron_clif_opt::taildup::Opts {
                    brif: true,
                    escape: true,
                    edge: true,
                    store: false,
                    store_icmp: false,
                    latch_only: false,
                },
            )
        },
        "taildup_store" => |f| {
            pliron_clif_opt::taildup::run_opts(
                f,
                &rustc_hash::FxHashMap::default(),
                pliron_clif_opt::taildup::Opts {
                    brif: true,
                    escape: true,
                    edge: true,
                    store: true,
                    store_icmp: true,
                    latch_only: false,
                },
            )
        },
        "edgesink" => pliron_clif_opt::edgesink::run,
        "foldforwarders" => clifpeep::foldforwarders,
        "zext_chain" => clifpeep::zext_chain,
        "dem64" => clifpeep::dem64,
        "clifpeep" => |f| clifpeep::run(f, false),
        "zipiv" => |f| {
            let mut cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
            cfg.compute(f);
            let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(f, &cfg);
            let mut la = cranelift_codegen::loop_analysis::LoopAnalysis::new();
            la.compute(f, &cfg, &dt);
            pliron_clif_opt::zipiv::run(f, &cfg, &dt, &la).0
        },
        "fusechains" => clifpeep::fusechains,
        "lcse" => clifpeep::lcse,
        "iconst128" => |f| clifpeep::iconst128(f, true, false, true),
        "unroll" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            let prof = std::collections::HashMap::default();
            pliron_clif_opt::unroll::run(
                f,
                &mut an,
                &rustc_hash::FxHashSet::default(),
                &pliron_clif_opt::vmap::VMap::default(),
                &prof,
            )
        },
        "loadsel" => clifpeep::loadsel,
        "mask01" => clifpeep::mask01,
        "memcall" => clifpeep::memcall,
        "ovkill" => |f| {
            let cfg = ControlFlowGraph::with_function(f);
            clifpeep::ovkill(f, &cfg)
        },
        "paramsink" => |f| {
            let cfg = ControlFlowGraph::with_function(f);
            let dt = DominatorTree::with_function(f, &cfg);
            paramsink::run(f, &dt).0
        },
        "punroll" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            let prof = std::collections::HashMap::default();
            pliron_clif_opt::punroll::run(f, &mut an, "filetest", &prof, false)
        },
        "rangefold" => rangefold::run,
        "rangefold_tree" => |f| rangefold::run_with(f, 3),
        "mergethread" => pliron_clif_opt::mergethread::run,
        "rebase" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::rebase::run(f, &mut an)
        },
        "lsr" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::lsr::run(f, &mut an)
        },
        "ldmerge" => pliron_clif_opt::ldmerge::run,
        "ldmerge_mask" => |f| pliron_clif_opt::ldmerge::run_with(f, true),
        "stmerge" => pliron_clif_opt::stmerge::run,
        "cmpmerge" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::cmpmerge::run(f, &mut an)
        },
        "tailmergep" => |f| pliron_clif_opt::tailmergep::run_with(f, true),
        "tailmergep_dedup" => |f| pliron_clif_opt::tailmergep::run_with(f, true),
        "wide128_phi" => |f| pliron_clif_opt::wide128::run(f, true),
        "exnconst" => pliron_clif_opt::exnconst::run,
        "rgmerge" => clifpeep::rgmerge,
        "sameargs" => |f| clifpeep::sameargs(f).0,
        "selargs" => clifpeep::selargs,
        "selargs_ext" => |f| clifpeep::selargs_with(f, true) + clifpeep::edge_selfcmp(f),
        "selfarg" => clifpeep::selfarg,
        "sgntest" => clifpeep::sgntest,
        "slp" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::slp::run(f, &mut an, &rustc_hash::FxHashSet::default(), true, false)
        },
        "sublea" => |f| {
            let cfg = ControlFlowGraph::with_function(f);
            clifpeep::sublea(f, Some(&cfg))
        },
        "uloads32" => clifpeep::uloads32,
        "unswitch" => |f| {
            let mut an = pliron_clif_opt::pipeline::Analysis::default();
            pliron_clif_opt::bcheck::unswitch(f, &mut an, "filetest")
        },
        "vecslot" => clifpeep::vecslot,
        "webmerge" => |f| clifpeep::webmerge(f).0,
        "wide_minmax" => clifpeep::wide_minmax,
        other => panic!("unknown pass {other:?} — register it in filetests.rs"),
    }
}

fn clif_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(clif_files(&p));
            } else if p.extension().is_some_and(|x| x == "clif") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn filetests() {
    // `punroll_*.clif` exercise the group unroll on loops of unknown
    // length, which the pass leaves rolled by default since 2026-11-13
    // (no trip count to justify the guard). The mechanism is what these
    // files test, so turn it back on; the knobs are read once per
    // process and this is the binary's only test.
    // SAFETY: set before anything reads the environment.
    unsafe {
        std::env::set_var("PLIRON_PUNROLL_COUNTED", "1");
        std::env::set_var("PLIRON_PUNROLL_SEARCH", "1");
        // `wide128_phi.clif`: the param split is what that file tests.
        std::env::set_var("PLIRON_WIDE128_PHI", "1");
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("filetests");
    let flags = Flags::new(settings::builder());
    let mut ran = 0;
    for path in clif_files(&dir) {
        let src = std::fs::read_to_string(&path).unwrap();
        let mut test: Option<&str> = None;
        let mut checks: Vec<&str> = vec![];
        let mut check_nots: Vec<&str> = vec![];
        let mut dcheck = false;
        for line in src.lines() {
            let line = line.trim();
            if let Some(t) = line.strip_prefix("; test ") {
                assert!(test.is_none(), "{path:?}: multiple `test` directives");
                test = Some(t.trim());
            } else if let Some(c) = line.strip_prefix("; check-not:") {
                check_nots.push(c.trim());
            } else if let Some(c) = line.strip_prefix("; check:") {
                checks.push(c.trim());
            } else if line == "; diffcheck" {
                dcheck = true;
            }
        }
        let t = test.unwrap_or_else(|| panic!("{path:?}: missing `; test <pass>`"));
        let p = pass(t);
        let mut funcs = cranelift_reader::parse_functions(&src)
            .unwrap_or_else(|e| panic!("{path:?}: parse failed: {e}"));
        for func in funcs.iter_mut() {
            let before = func.clone();
            let n = p(func);
            let _ = n; // `check`/`check-not` lines assert the shape
            if let Err(e) = cranelift_codegen::verify_function(func, &flags) {
                panic!("{path:?}: {t} produced invalid IR: {e}\n{}", func.display());
            }
            if dcheck && func.signature.call_conv == cranelift_codegen::isa::CallConv::Fast {
                diffcheck(&before, func, &DcFacts::default(), &DcConfig::default())
                    .unwrap_or_else(|e| panic!("{path:?}: {t} broke semantics: {e}"));
            }
            let text = func.display().to_string();
            for c in &checks {
                assert!(text.contains(c), "{path:?}: missing `{c}` in:\n{text}");
            }
            for c in &check_nots {
                assert!(!text.contains(c), "{path:?}: found `{c}` in:\n{text}");
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "no .clif files under {}", dir.display());
    eprintln!("filetests: ran {ran} files");
}
