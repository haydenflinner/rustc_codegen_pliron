//! `PLIRON_XCRATE_BODY=1` (opt-in): the `available_externally`
//! equivalent. rustc hands LLVM MIR for every `cross_crate_inlinable` +
//! `is_mir_available` callee; our inliner previously refused them all
//! with `external (no body in this CGU)` — hot cross-crate leaves like
//! regex-automata's `try_is_word_character` stayed calls LLVM never
//! emits. This module walks each CGU's direct call edges (transitively:
//! an imported body's own inlinable callees qualify too), materializes
//! the MIR for the survivors as `Internal` pliron-IR bodies marked
//! `st.xcrate_body`, and lets the inliner's cost model decide per site.
//! `inline::xcrate_erased` then erases every imported body back to a
//! bodiless `Import`, so no symbol is ever emitted for them — the
//! upstream crate exports the real definition (the same symbol the
//! callers already linked before the import).

use rustc_hash::FxHashSet;
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, InstanceKind, TyCtxt};

/// Per-body `size_estimate` cap for an import candidate
/// (`PLIRON_XCRATE_BODY_MAX`).
fn max_size() -> usize {
    crate::env_get("PLIRON_XCRATE_BODY_MAX")
        .and_then(|s| s.parse().ok())
        .unwrap_or(256)
}

/// Total imports per CGU (`PLIRON_XCRATE_BODY_N`): the walk stays
/// linear in the reachable `cross_crate_inlinable` set.
fn max_count() -> usize {
    crate::env_get("PLIRON_XCRATE_BODY_N")
        .and_then(|s| s.parse().ok())
        .unwrap_or(512)
}

/// Whether this CGU collects imports. Imports exist to feed the IR
/// inliner, so an `OptLevel::No` build (where `iropt_head` never runs
/// and nothing would erase them) skips the work entirely.
pub(crate) fn on(tcx: TyCtxt<'_>) -> bool {
    crate::env_is("PLIRON_XCRATE_BODY", "1")
        && tcx.sess.opts.optimize != rustc_session::config::OptLevel::No
        && !crate::repart::active(tcx)
}

/// Direct call edges of one MIR body, monomorphized through the
/// caller's args (the `repart::direct_call_insts` walk, kept local so
/// this feature has no repart coupling).
fn call_insts<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> Vec<Instance<'tcx>> {
    let body = tcx.instance_mir(inst.def);
    let env = ty::TypingEnv::fully_monomorphized();
    let mono = |t: ty::Ty<'tcx>| {
        inst.try_instantiate_mir_and_normalize_erasing_regions(
            tcx,
            env,
            ty::EarlyBinder::bind(tcx, t),
        )
        .ok()
    };
    let mut out = Vec::new();
    for data in body.basic_blocks.iter() {
        let Some(t) = &data.terminator else { continue };
        let (mir::TerminatorKind::Call { func, .. }
        | mir::TerminatorKind::TailCall { func, .. }) = &t.kind
        else {
            continue;
        };
        let Some(fty) = mono(func.ty(body, tcx)) else {
            continue;
        };
        let ty::FnDef(def_id, args) = *fty.kind() else {
            continue;
        };
        let Some(args) = args.no_bound_vars() else {
            continue;
        };
        if let Ok(Some(i)) = Instance::try_resolve(tcx, env, def_id, args) {
            out.push(i);
        }
    }
    out
}

/// The external callees whose MIR this CGU should materialize for the
/// inliner. `roots` are the CGU's own instances (mono fns + xcgu extra
/// copies); `have` holds every symbol name already bound here, so an
/// import never collides with a local definition. Transitively walks
/// each candidate's own call edges — an inlined body whose callees
/// stay external wins less than one whose inlinable chain came along.
pub(crate) fn collect<'tcx>(
    tcx: TyCtxt<'tcx>,
    roots: &[Instance<'tcx>],
    have: &mut FxHashSet<String>,
) -> Vec<Instance<'tcx>> {
    let (max_size, max_count) = (max_size(), max_count());
    let mut out = Vec::new();
    let mut seen: FxHashSet<rustc_hir::def_id::DefId> = FxHashSet::default();
    let mut work: Vec<Instance<'tcx>> = roots.to_vec();
    while let Some(inst) = work.pop() {
        if out.len() >= max_count {
            break;
        }
        for callee in call_insts(tcx, inst) {
            let InstanceKind::Item(d) = callee.def else {
                continue;
            };
            if d.is_local() || !seen.insert(d) {
                continue;
            }
            let (conc, cci, ima) = (
                crate::devirt::concrete(tcx, d),
                tcx.cross_crate_inlinable(d),
                tcx.is_mir_available(d),
            );
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::stats", tracing::Level::DEBUG)
                && crate::env_set("PLIRON_XCRATE_BODY_DBG")
            {
                tracing::debug!(
                    target: "pliron::stats",
                    "xcrate cand {} concrete={conc} cross_inlinable={cci} mir_avail={ima}",
                    tcx.def_path_str(d)
                );
            }
            // `concrete`: only non-generic bodies can be materialized as
            // `Item` instances directly (closures count: `Instance::mono`
            // on their DefId would panic on the synthetic generics, so
            // keep the resolved instance's args).
            if !conc || !cci || !ima {
                continue;
            }
            if !have.insert(tcx.symbol_name(callee).name.to_string()) {
                continue;
            }
            if tcx.size_estimate(callee) > max_size {
                continue;
            }
            out.push(callee);
            work.push(callee);
        }
    }
    out
}
