//! Backend-owned mono-item slot assignment (`PLIRON_REPART`, spike).
//!
//! rustc still chooses the CGU count and names. This module treats those as
//! object slots, flattens their ordinary function roots into one pool, pins
//! interface/exactly-once items to the upstream slot, and assigns movable
//! roots greedily by the partition's size estimate. It is deliberately a
//! seam prototype: the cost model is rustc's estimate, not pliron's, and
//! incremental compilation keeps the upstream assignment.

use std::cmp::Reverse;

use rustc_attr_ir::{InlineAttr, Linkage};
use rustc_hash::{FxHashMap, FxHashSet};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as F;
use rustc_middle::mir;
use rustc_middle::mono::{CodegenUnit, MonoItem, MonoItemData, Visibility};
use rustc_middle::ty::{self, Instance, InstanceKind, Ty, TyCtxt};

pub(crate) struct Plan<'tcx> {
    by_slot: FxHashMap<String, Vec<(MonoItem<'tcx>, MonoItemData)>>,
    order: Vec<String>,
    /// Symbol -> slot holding the single elected hidden-external definition
    /// of a shared internal/inlined implementation.
    homes: FxHashMap<String, String>,
    /// `(slot, symbol)` local copies that may be erased to imports after
    /// inlining because `homes` guarantees their definition elsewhere.
    home_copies: FxHashSet<(String, String)>,
    /// Symbols whose planned definition is visible across object boundaries.
    linkable: FxHashSet<String>,
    moved: usize,
    movable: usize,
    copies_added: usize,
}

pub(crate) fn requested() -> bool {
    crate::env_get("PLIRON_REPART").is_some_and(|v| v != "0")
}

/// Repartitioning is an explicit non-incremental experiment. Reuse is keyed
/// by upstream CGU names, while a global plan can move inputs across those
/// names; silently mixing the two would make reuse evidence meaningless.
pub(crate) fn active<'tcx>(tcx: TyCtxt<'tcx>) -> bool {
    requested()
        && tcx.sess.opts.incremental.is_none()
        && !tcx.sess.target.is_like_wasm
        // Blind devirt has its own upstream-membership promotion table;
        // combining it with planned copies needs a plan-aligned target
        // table rather than another owner. Keep the experiments disjoint.
        && !crate::devirt::enabled()
        && tcx.collect_and_partition_mono_items(()).codegen_units.len() > 1
}

fn movable_root<'tcx>(tcx: TyCtxt<'tcx>, item: MonoItem<'tcx>, data: MonoItemData) -> bool {
    if data.inlined || !matches!(data.linkage, Linkage::Internal | Linkage::External) {
        return false;
    }
    let MonoItem::Fn(inst) = item else {
        return false;
    };
    if !matches!(inst.def, InstanceKind::Item(_) | InstanceKind::Shim(_))
        || tcx.is_entrypoint(inst.def_id())
    {
        return false;
    }
    // A concrete dependency item is already defined by the dependency's
    // archive. Moving it is not useful, and downstream ownership must never
    // be confused with that canonical definition (tests/xcgulink).
    if inst.args.is_empty() && matches!(inst.def, InstanceKind::Item(def_id) if !def_id.is_local())
    {
        return false;
    }
    let a = tcx.codegen_instance_attrs(inst.def);
    let bad = F::NAKED
        | F::NO_MANGLE
        | F::RUSTC_STD_INTERNAL_SYMBOL
        | F::USED_COMPILER
        | F::USED_LINKER
        | F::THREAD_LOCAL
        | F::FOREIGN_ITEM
        | F::EXTERNALLY_IMPLEMENTABLE_ITEM
        | F::ALLOCATOR
        | F::DEALLOCATOR
        | F::REALLOCATOR
        | F::ALLOCATOR_ZEROED;
    if a.flags.intersects(bad)
        || a.symbol_name.is_some()
        || a.linkage.is_some()
        || a.link_section.is_some()
    {
        return false;
    }
    if let InstanceKind::Item(def_id) = inst.def
        && matches!(
            tcx.def_kind(def_id),
            rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn
        )
        && !tcx.fn_sig(def_id).skip_binder().abi().is_rustic_abi()
    {
        return false;
    }
    true
}

fn sym<'tcx>(tcx: TyCtxt<'tcx>, item: MonoItem<'tcx>) -> String {
    item.symbol_name(tcx).name.to_string()
}

fn identity_slots<'tcx>(
    tcx: TyCtxt<'tcx>,
    parts: &[CodegenUnit<'tcx>],
) -> Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> {
    parts
        .iter()
        .map(|p| {
            let mut s: Vec<_> = p.items().iter().map(|(&i, &d)| (i, d)).collect();
            s.sort_by_cached_key(|&(item, _)| sym(tcx, item));
            s
        })
        .collect()
}


/// Coarse lowered-text estimate for one copy that survives as a body.
/// The shape break is empirical but structural: bodies carrying several
/// calls do not collapse the way leaf scaffolding does, and rustc's own
/// MIR estimate only separates the large-parser band coarsely. This is
/// intentionally a decision-tree estimator, not a fitted per-instruction
/// model; calibration lives in docs/history/2026-12-07-repartition-cost.md.
fn copy_lowered_bytes(mir_size: usize, uses: usize, inline: u8) -> usize {
    if inline == 3 && mir_size >= 80 {
        1_200
    } else if mir_size >= 100 {
        1_300
    } else if mir_size >= 50 {
        1_000
    } else if uses >= 4 {
        900
    } else if mir_size >= 16 {
        300
    } else if mir_size <= 3 {
        180
    } else {
        110
    }
}

/// Survival and local-copy value estimate, both in permille. `survival` is
/// the counterfactual probability that this occurrence emits bytes when it
/// is left local. `benefit` is the part of those bytes we do not count as a
/// dedup win because a surviving local copy can still pay for itself through
/// local-call optimization even when it did not inline away.
#[derive(Clone, Copy, Default)]
struct OccEstimate {
    survival: u32,
    benefit: u32,
    bytes: usize,
}

fn copy_estimate(
    mir_size: usize,
    uses: usize,
    loopy: bool,
    inline: u8,
    glue: bool,
    trait_impl: bool,
    callers: usize,
    dcallers: usize,
) -> OccEstimate {
    let bytes = copy_lowered_bytes(mir_size, uses, inline);
    if callers == 0 || inline == 2 {
        // Orphaned copies are dead before lowering; always-inline copies
        // leave no out-of-line body. (A data reference still makes the
        // former impossible in this graph: it is a `used` caller.)
        return OccEstimate { bytes, ..Default::default() };
    }
    if inline == 3 {
        // `#[inline(never)]` cannot be consumed by the inliner. It can
        // still disappear with a dead caller, but a live reference leaves
        // the body in place. Keep a small local-IPO benefit charge.
        return OccEstimate { survival: 800, benefit: 200, bytes };
    }
    if dcallers == 0 {
        // The used-item graph cannot tell a call from a function-value
        // reference; the MIR direct-edge scan can. Address/data-held trait
        // methods are the crisp case: regex-syntax and memchr both keep
        // effectively every such copy, because there is no call edge the
        // inliner can consume. Non-trait unresolved edges are not evidence
        // enough — some are resolution gaps rather than real data holds.
        if trait_impl {
            return OccEstimate { survival: 950, benefit: 0, bytes };
        }
        return OccEstimate { survival: 20, benefit: 500, bytes };
    }
    // Direct callers give the inliner a real edge. Most such copies are
    // scaffolding and disappear; drop glue survives more often through
    // caller structures that remain callable, and large/call-carrying or
    // looping bodies are the small high-cost tail. These numbers are
    // survival probabilities, not inline probabilities.
    let mut survival = if glue { 110 } else { 16 };
    if mir_size >= 80 {
        survival += 35;
    }
    if uses >= 4 {
        survival += 20;
    }
    if loopy {
        survival += 15;
    }
    OccEstimate {
        survival: survival.min(250),
        benefit: if glue { 300 } else { 700 },
        bytes,
    }
}

/// Estimate every planned function occurrence. The graph scans each distinct
/// MIR body at most twice (once for shape, once to resolve direct calls) and
/// then reverses the plan's used-item edges per slot. It is linear in the
/// plan plus MIR; the cost question is inherently crate-graph-shaped, so the
/// alternative is repeatedly re-deriving the same edges in heuristics.
fn occurrence_estimates<'tcx>(
    tcx: TyCtxt<'tcx>,
    order: &[String],
    slots: &[Vec<(MonoItem<'tcx>, MonoItemData)>],
) -> Vec<FxHashMap<MonoItem<'tcx>, OccEstimate>> {
    let mut uses: FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>> = FxHashMap::default();
    let mut shapes: FxHashMap<MonoItem<'tcx>, Shape> = FxHashMap::default();
    let mut direct: FxHashMap<MonoItem<'tcx>, FxHashSet<MonoItem<'tcx>>> = FxHashMap::default();
    for items in slots {
        for &(item, _) in items {
            let MonoItem::Fn(inst) = item else { continue };
            uses.entry(item).or_insert_with(|| {
                crate::xcgu::used(tcx, inst).unwrap_or(&[]).iter().map(|u| u.node).collect()
            });
            shapes.entry(item).or_insert_with(|| {
                let deps = uses.get(&item).map(Vec::as_slice).unwrap_or(&[]);
                shape(tcx, inst, deps)
            });
            direct.entry(item).or_insert_with(|| {
                direct_call_insts(tcx, inst).into_iter().map(MonoItem::Fn).collect()
            });
        }
    }
    let mut out = Vec::with_capacity(slots.len());
    for (name, items) in order.iter().zip(slots.iter()) {
        let _ = name;
        let mut rev: FxHashMap<MonoItem<'tcx>, usize> = FxHashMap::default();
        let mut drev: FxHashMap<MonoItem<'tcx>, usize> = FxHashMap::default();
        for &(caller, _) in items {
            if let Some(deps) = uses.get(&caller) {
                for &dep in deps {
                    if dep != caller && matches!(dep, MonoItem::Fn(_)) {
                        *rev.entry(dep).or_insert(0) += 1;
                    }
                }
            }
            if let Some(deps) = direct.get(&caller) {
                for &dep in deps {
                    if dep != caller {
                        *drev.entry(dep).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut costs = FxHashMap::default();
        for &(item, data) in items {
            let MonoItem::Fn(_) = item else { continue };
            let sh = shapes.get(&item).copied().unwrap_or_default();
            costs.insert(
                item,
                copy_estimate(
                    data.size_estimate,
                    sh.uses,
                    sh.loopy,
                    sh.inline,
                    sh.drop_glue,
                    sh.trait_impl,
                    rev.get(&item).copied().unwrap_or(0),
                    drev.get(&item).copied().unwrap_or(0),
                ),
            );
        }
        out.push(costs);
    }
    out
}

/// Elect and apply the plan's symbol ownership before codegen starts.
///
/// The elected owner is promoted in `MonoItemData` itself; non-owner copies
/// stay local bodies until `home_copies` has given inlining its chance. That
/// ordering is deliberate: predefinition never has to consult a mutable
/// side table, and erasure happens before ABI-rewriting passes, so an import
/// can never inherit facts or attributes computed for a differently shaped
/// rewritten copy.
fn apply_ownership<'tcx>(
    tcx: TyCtxt<'tcx>,
    order: &[String],
    slots: &mut [Vec<(MonoItem<'tcx>, MonoItemData)>],
) -> (
    FxHashMap<String, String>,
    FxHashSet<(String, String)>,
    FxHashSet<String>,
) {
    // sym -> (root holder, first inlined holder, holders, any inlined,
    //         always-elect, max size)
    let mut h: FxHashMap<String, (Option<String>, Option<String>, u32, bool, bool, usize)> =
        FxHashMap::default();
    for (name, items) in order.iter().zip(slots.iter()) {
        for &(item, data) in items {
            let MonoItem::Fn(inst) = item else { continue };
            // A concrete dependency item already has a canonical archive
            // definition upstream. It is never eligible to become our
            // hidden-external home; doing so was the xcgulink duplicate-
            // symbol bug.
            if inst.args.is_empty()
                && matches!(inst.def, InstanceKind::Item(def_id) if !def_id.is_local())
            {
                continue;
            }
            let e = h.entry(tcx.symbol_name(inst).name.to_string()).or_default();
            e.2 += 1;
            e.4 |= matches!(
                inst.def,
                InstanceKind::Shim(rustc_middle::ty::ShimKind::DropGlue(_, _))
            );
            e.5 = e.5.max(data.size_estimate);
            if data.inlined {
                e.1.get_or_insert_with(|| name.clone());
                e.3 = true;
            } else {
                e.0 = Some(name.clone());
            }
        }
    }
    let limit = crate::env_get("PLIRON_XCGU_MONOMIN")
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let cost_model = crate::env_is("PLIRON_REPART_COSTHOMES", "1");
    let homes: FxHashMap<String, String> = if cost_model {
        let estimates = occurrence_estimates(tcx, order, slots);
        h.into_iter()
            .filter(|(_, (_, _, n, any_inlined, _, _))| *any_inlined && *n >= 2)
            .filter_map(|(s, (root, inl, _, _, always, size))| {
                root.or(inl).map(|o| (s, o, always, size))
            })
            .filter(|(s, owner, always, size)| {
                // Keep the established glue/size floor: regex identity loses
                // about 6.5 KB if even the unconditional glue homes are
                // removed. The new decision is additive and deliberately
                // conservative: only high-confidence copy classes (address-
                // held trait methods and inline(never) bodies, represented
                // by benefit <= 200 permille) count toward the dedup value;
                // ordinary direct-call copies still carry too much local
                // optimization value for a first placement rule.
                if *always || *size >= limit {
                    return true;
                }
                let mut duplicate_numer = 0usize;
                let mut body_bytes = 0usize;
                for (si, items) in slots.iter().enumerate() {
                    for &(item, data) in items {
                        let MonoItem::Fn(inst) = item else { continue };
                        if tcx.symbol_name(inst).name != &**s {
                            continue;
                        }
                        let est = estimates[si].get(&item).copied().unwrap_or_default();
                        body_bytes = body_bytes.max(est.bytes);
                        if data.inlined && est.benefit <= 200 {
                            duplicate_numer += est.bytes
                                .saturating_mul(est.survival as usize)
                                .saturating_mul(1000usize.saturating_sub(est.benefit as usize));
                        }
                    }
                }
                let owner_is_required_root = order.iter().position(|n| n == owner).is_some_and(|oi| {
                    slots[oi].iter().any(|&(item, data)| {
                        matches!(item, MonoItem::Fn(inst) if tcx.symbol_name(inst).name == &**s)
                            && !data.inlined
                            && data.linkage != Linkage::Internal
                    })
                });
                let owner_cost = if owner_is_required_root { 0 } else { body_bytes };
                duplicate_numer > owner_cost.saturating_mul(1_000_000)
            })
            .map(|(s, owner, _, _)| (s, owner))
            .collect()
    } else {
        h.into_iter()
            .filter(|(_, (_, _, n, any_inlined, always, size))| {
                *any_inlined && (*always || *size >= limit) && *n >= 2
            })
            .filter_map(|(s, (root, inl, _, _, _, _))| root.or(inl).map(|o| (s, o)))
            .collect()
    };

    let mut home_copies = FxHashSet::default();
    let mut strong_defs: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for (name, items) in order.iter().zip(slots.iter_mut()) {
        for &mut (item, ref mut data) in items.iter_mut() {
            let MonoItem::Fn(inst) = item else { continue };
            let sym = tcx.symbol_name(inst).name.to_string();
            let owner = homes.get(&sym);
            if owner == Some(name) && data.linkage == Linkage::Internal {
                // The plan owns this promotion: exactly one occurrence may
                // become hidden-external. Hidden does not make a static-link
                // symbol local, so every other occurrence must remain local
                // (or be erased to an import later).
                data.linkage = Linkage::External;
                data.visibility = Visibility::Hidden;
            } else if owner.is_some_and(|o| o != name)
                && data.inlined
                && data.linkage == Linkage::Internal
            {
                home_copies.insert((name.clone(), sym));
            }
        }
    }

    // Validate the ownership invariant before any object is emitted: at most
    // one strong global definition per symbol. Weak/ODR and linkonce forms
    // are mergeable by the linker and retain upstream semantics.
    let mut linkable = FxHashSet::default();
    for (name, items) in order.iter().zip(slots.iter()) {
        for &(item, data) in items {
            let MonoItem::Fn(inst) = item else { continue };
            let sym = tcx.symbol_name(inst).name.to_string();
            match data.linkage {
                Linkage::External => {
                    strong_defs
                        .entry(sym.clone())
                        .or_default()
                        .push(name.clone());
                    linkable.insert(sym);
                }
                Linkage::WeakAny
                | Linkage::WeakODR
                | Linkage::LinkOnceAny
                | Linkage::LinkOnceODR => {
                    linkable.insert(sym);
                }
                _ => {}
            }
        }
    }
    for (sym, defs) in strong_defs {
        assert!(
            defs.len() <= 1,
            "repart ownership invariant violated: strong symbol {sym} defined in {defs:?}"
        );
    }
    for (slot, sym) in &home_copies {
        let owner = homes.get(sym).expect("home copy without owner");
        assert_ne!(owner, slot, "home copy elected as its own owner: {sym}");
        assert!(
            linkable.contains(sym),
            "home copy owner is not linkable across objects: {sym}"
        );
    }
    (homes, home_copies, linkable)
}

fn finish_plan<'tcx>(
    tcx: TyCtxt<'tcx>,
    order: Vec<String>,
    mut slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>>,
    moved: usize,
    movable: usize,
    copies_added: usize,
) -> Plan<'tcx> {
    let (homes, home_copies, linkable) = apply_ownership(tcx, &order, &mut slots);
    for s in &mut slots {
        s.sort_by_cached_key(|&(item, _)| sym(tcx, item));
    }
    let by_slot = order
        .iter()
        .cloned()
        .zip(slots)
        .collect::<FxHashMap<_, _>>();
    Plan {
        by_slot,
        order,
        homes,
        home_copies,
        linkable,
        moved,
        movable,
        copies_added,
    }
}

/// Whether a missing callee can be materialized as an additional local copy
/// without changing user-visible semantics. This deliberately ignores the
/// xcgu size/cold heuristics: those decide whether a speculative copy is
/// profitable, while this predicate decides whether a required copy is legal.
fn copyable_required<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
    if !matches!(inst.def, InstanceKind::Item(_) | InstanceKind::Shim(_)) {
        return false;
    }
    let a = tcx.codegen_instance_attrs(inst.def);
    let bad = F::NAKED
        | F::NO_MANGLE
        | F::RUSTC_STD_INTERNAL_SYMBOL
        | F::USED_COMPILER
        | F::USED_LINKER
        | F::THREAD_LOCAL
        | F::FOREIGN_ITEM
        | F::EXTERNALLY_IMPLEMENTABLE_ITEM
        | F::ALLOCATOR
        | F::DEALLOCATOR
        | F::REALLOCATOR
        | F::ALLOCATOR_ZEROED;
    if a.flags.intersects(bad)
        || a.symbol_name.is_some()
        || a.linkage.is_some()
        || a.link_section.is_some()
    {
        return false;
    }
    if let InstanceKind::Item(def_id) = inst.def
        && matches!(
            tcx.def_kind(def_id),
            rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn
        )
        && !tcx.fn_sig(def_id).skip_binder().abi().is_rustic_abi()
    {
        return false;
    }
    true
}

/// MIR/attribute shape facts used only by the measurement dump. They are
/// deliberately structural rather than symbol-shape heuristics: the cost
/// model has to predict what this pipeline does to a body, not recognize
/// one benchmark's function names.
#[derive(Default, Clone, Copy)]
struct Shape {
    blocks: usize,
    stmts: usize,
    calls: usize,
    indirect_calls: usize,
    loopy: bool,
    uses: usize,
    warm_uses: usize,
    inline: u8,
    cold: bool,
    drop_glue: bool,
    trait_impl: bool,
}

fn shape<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, used: &[MonoItem<'tcx>]) -> Shape {
    let body = tcx.instance_mir(inst.def);
    let doms = body.basic_blocks.dominators();
    let mut out = Shape {
        blocks: body.basic_blocks.len(),
        ..Default::default()
    };
    for (bb, data) in body.basic_blocks.iter_enumerated() {
        out.stmts += data.statements.len();
        let Some(t) = &data.terminator else { continue };
        match &t.kind {
            mir::TerminatorKind::Call { func, .. } => {
                out.calls += 1;
                if matches!(
                    func.ty(body, tcx).kind(),
                    rustc_middle::ty::TyKind::FnPtr(..)
                ) {
                    out.indirect_calls += 1;
                }
            }
            mir::TerminatorKind::TailCall { .. } => out.calls += 1,
            _ => {}
        }
        for s in t.successors() {
            if doms.is_reachable(bb) && doms.dominates(s, bb) {
                out.loopy = true;
            }
        }
    }
    out.uses = used
        .iter()
        .filter(|u| matches!(u, MonoItem::Fn(_)) && crate::xcgu::needs_body(tcx, u))
        .count();
    out.warm_uses = used
        .iter()
        .filter(|u| match u {
            MonoItem::Fn(c) => {
                crate::xcgu::needs_body(tcx, u)
                    && !tcx.codegen_instance_attrs(c.def).flags.contains(F::COLD)
            }
            _ => false,
        })
        .count();
    let a = tcx.codegen_instance_attrs(inst.def);
    out.inline = match a.inline {
        InlineAttr::Hint => 1,
        InlineAttr::Always | InlineAttr::Force { .. } => 2,
        InlineAttr::Never => 3,
        _ => 0,
    };
    out.cold = a.flags.contains(F::COLD);
    out.drop_glue = matches!(
        inst.def,
        InstanceKind::Shim(rustc_middle::ty::ShimKind::DropGlue(..))
    );
    out.trait_impl = matches!(
        inst.def,
        InstanceKind::Item(def_id)
            if tcx.impl_of_assoc(def_id).is_some_and(|i| tcx.impl_opt_trait_ref(i).is_some())
    );
    out
}

/// Directly resolved call/drop edges of one MIR body. `items_of_instance`
/// deliberately does not distinguish "called" from "address taken", but
/// those are different survival mechanisms: a call can inline away, while
/// a function reference in data cannot.
fn direct_call_insts<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> FxHashSet<Instance<'tcx>> {
    let body = tcx.instance_mir(inst.def);
    let env = ty::TypingEnv::fully_monomorphized();
    let mono = |t: Ty<'tcx>| {
        inst.try_instantiate_mir_and_normalize_erasing_regions(
            tcx,
            env,
            ty::EarlyBinder::bind(tcx, t),
        )
        .ok()
    };
    let mut out = FxHashSet::default();
    for data in body.basic_blocks.iter() {
        let Some(t) = &data.terminator else { continue };
        match &t.kind {
            mir::TerminatorKind::Call { func, .. } | mir::TerminatorKind::TailCall { func, .. } => {
                let Some(fty) = mono(func.ty(body, tcx)) else {
                    continue;
                };
                let ty::FnDef(def_id, args) = *fty.kind() else {
                    continue;
                };
                let Some(args) = args.no_bound_vars() else {
                    continue;
                };
                out.insert(ty::Instance::expect_resolve(
                    tcx,
                    env,
                    def_id,
                    args,
                    t.source_info.span,
                ));
            }
            mir::TerminatorKind::Drop { place, .. } => {
                if let Some(ty) = mono(place.ty(body, tcx).ty) {
                    out.insert(Instance::resolve_drop_glue(tcx, ty));
                }
            }
            _ => {}
        }
    }
    out
}

/// Add the local-copy closure each destination slot needs. Upstream's
/// `inlined` copies are placed for the upstream partition; moving a root can
/// carry references into a slot that never needed those copies before. This
/// is the backend-owned copy decision in miniature: a missing non-linkable
/// body is copied here when copies are semantics-preserving, and movement is
/// abandoned when one cannot be represented safely.
fn add_copy_closure<'tcx>(
    tcx: TyCtxt<'tcx>,
    slots: &mut [Vec<(MonoItem<'tcx>, MonoItemData)>],
    copies_added: &mut usize,
) -> bool {
    let mut linkable: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    let mut known_data: FxHashMap<MonoItem<'tcx>, MonoItemData> = FxHashMap::default();
    for s in slots.iter() {
        for &(item, data) in s {
            known_data.entry(item).or_insert(data);
            if data.linkage != Linkage::Internal {
                linkable.insert(item);
            }
        }
    }
    for s in slots.iter_mut() {
        let mut present: FxHashSet<MonoItem<'tcx>> = s.iter().map(|&(item, _)| item).collect();
        let mut i = 0;
        while i < s.len() {
            let item = s[i].0;
            if let MonoItem::Fn(inst) = item
                && let Some(us) = crate::xcgu::used(tcx, inst)
            {
                for u in us {
                    let need = u.node;
                    if !crate::xcgu::needs_body(tcx, &need)
                        || present.contains(&need)
                        || linkable.contains(&need)
                    {
                        continue;
                    }
                    let MonoItem::Fn(dep) = need else {
                        tracing::info!(target: "pliron::stats",
                            "repart fallback: non-copyable static/global-asm dependency");
                        return false;
                    };
                    if !copyable_required(tcx, dep) {
                        tracing::info!(target: "pliron::stats",
                            "repart fallback: uncopyable dependency {}",
                            rustc_middle::ty::print::with_no_trimmed_paths!(dep.to_string()));
                        return false;
                    }
                    let mut data = known_data.get(&need).copied().unwrap_or(MonoItemData {
                        inlined: true,
                        linkage: Linkage::Internal,
                        visibility: Visibility::Default,
                        size_estimate: tcx.size_estimate(dep),
                    });
                    data.inlined = true;
                    data.linkage = Linkage::Internal;
                    data.visibility = Visibility::Default;
                    present.insert(need);
                    s.push((need, data));
                    *copies_added += 1;
                }
            }
            i += 1;
        }
    }
    true
}

fn build_plan<'tcx>(tcx: TyCtxt<'tcx>) -> Plan<'tcx> {
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    let n = parts.len();
    let order: Vec<String> = parts
        .iter()
        .map(|p| p.name().as_str().to_string())
        .collect();
    let mut slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = vec![Vec::new(); n];
    let mut movable: Vec<(MonoItem<'tcx>, MonoItemData, usize)> = Vec::new();

    for (pi, p) in parts.iter().enumerate() {
        for (&item, &data) in p.items() {
            // Coverage's dead-code CGU is a semantic container in LLVM's
            // backend. Pliron does not consume that marker yet, but moving
            // items out of it would make a future consumer wrong by design.
            if p.is_code_coverage_dead_code_cgu() || !movable_root(tcx, item, data) {
                slots[pi].push((item, data));
            } else {
                movable.push((item, data, pi));
            }
        }
    }

    let identity = crate::env_get("PLIRON_REPART") == Some("identity");
    let mut loads: Vec<usize> = slots
        .iter()
        .map(|s| s.iter().map(|(_, d)| d.size_estimate).sum())
        .collect();
    movable.sort_by_cached_key(|&(item, data, _)| (Reverse(data.size_estimate), sym(tcx, item)));

    // Keep the largest movable root of every upstream CGU anchored there.
    // Besides preserving non-empty objects in the common case, this makes
    // the spike a regrouping rather than a wholesale compaction experiment.
    // The sorted walk also makes ties independent of hash-table iteration.
    let movable_len = movable.len();
    let mut anchored = vec![false; movable_len];
    for pi in 0..n {
        if let Some(mi) = movable.iter().position(|&(_, _, orig)| orig == pi) {
            anchored[mi] = true;
        }
    }

    let mut moved = 0;
    for (mi, (item, data, orig)) in movable.into_iter().enumerate() {
        let dst = if identity || anchored[mi] {
            orig
        } else {
            (0..n).min_by_key(|&i| (loads[i], i)).unwrap_or(orig)
        };
        moved += usize::from(dst != orig);
        let mut data = data;
        if dst != orig && data.linkage == Linkage::Internal {
            // Upstream's Internal root was only valid because every foreign
            // user either had its own local copy or was in the same CGU. Once
            // the root moves, foreign objects need a linkable definition.
            // Hidden-external is global for the static linker but invisible
            // outside the final artifact; concrete dependency items are
            // pinned above, so this cannot claim a dependency archive's
            // canonical symbol.
            data.linkage = Linkage::External;
            data.visibility = Visibility::Hidden;
        }
        loads[dst] = loads[dst].saturating_add(data.size_estimate);
        slots[dst].push((item, data));
    }

    let mut copies_added = 0;
    if !add_copy_closure(tcx, &mut slots, &mut copies_added) {
        tracing::info!(target: "pliron::stats",
            "repart: copy closure cannot be represented; using upstream placement");
        return finish_plan(tcx, order, identity_slots(tcx, parts), 0, movable_len, 0);
    }
    let p = finish_plan(tcx, order, slots, moved, movable_len, copies_added);
    if pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats",
            "repart: {moved}/{movable_len} movable roots reassigned across {n} slots, {copies_added} closure copies, {} elected homes, {} non-owner copies",
            p.homes.len(), p.home_copies.len());
    }
    p
}

fn plan<'tcx>(tcx: TyCtxt<'tcx>) -> &'tcx Plan<'tcx> {
    static P: std::sync::OnceLock<Plan<'static>> = std::sync::OnceLock::new();
    let p = P.get_or_init(|| unsafe {
        std::mem::transmute::<Plan<'tcx>, Plan<'static>>(build_plan(tcx))
    });
    unsafe { std::mem::transmute::<&'static Plan<'static>, &'tcx Plan<'tcx>>(p) }
}

/// The items to emit in the object slot named `cgu_name`. With the experiment
/// off this is exactly rustc's partition order.
pub(crate) fn items<'tcx>(
    tcx: TyCtxt<'tcx>,
    cgu: &CodegenUnit<'tcx>,
) -> Vec<(MonoItem<'tcx>, MonoItemData)> {
    if !active(tcx) {
        return cgu.items_in_deterministic_order(tcx);
    }
    plan(tcx)
        .by_slot
        .get(cgu.name().as_str())
        .cloned()
        .unwrap_or_else(|| cgu.items_in_deterministic_order(tcx))
}

/// `PLIRON_XCGU_HOME=mono` ownership for shared `inlined` mono items, but
/// computed over the backend-owned assignment rather than rustc's upstream
/// placement. This is the ownership table the archive-linking fix needs:
/// exactly one planned slot is the hidden-external home and every other
/// occurrence is either local or an import.
pub(crate) fn inlined_home<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashMap<String, String> {
    static M: std::sync::OnceLock<FxHashMap<String, String>> = std::sync::OnceLock::new();
    M.get_or_init(|| plan(tcx).homes.clone())
}

/// Whether this slot's occurrence of `sym` is a non-owner copy that may be
/// erased to an import after inlining. This is the plan-native replacement
/// for deriving the same fact indirectly from `inlined_home` at codegen time.
pub(crate) fn home_copy<'tcx>(tcx: TyCtxt<'tcx>, slot: &str, sym: &str) -> bool {
    active(tcx)
        && plan(tcx)
            .home_copies
            .contains(&(slot.to_string(), sym.to_string()))
}

/// The symbols whose planned definitions can satisfy references from another
/// object. In repart mode this replaces the upstream-membership-shaped
/// `xcgu::home_linkable` table.
pub(crate) fn home_linkable<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashSet<String> {
    static L: std::sync::OnceLock<FxHashSet<String>> = std::sync::OnceLock::new();
    L.get_or_init(|| plan(tcx).linkable.clone())
}

/// Symbols promoted hidden-external under the backend-owned plan. Unlike
/// the xcgu workaround this intentionally excludes `dep_promoted` and the
/// copyable-copy promotion scan: repartitioned copy closure entries are
/// ordinary planned mono items, and promoting every occurrence of those
/// would manufacture exactly the multi-object duplicate-symbol failure the
/// ownership table exists to prevent.
pub(crate) fn promoted<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashSet<String> {
    static P: std::sync::OnceLock<FxHashSet<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| inlined_home(tcx).keys().cloned().collect())
}

/// Tracing/dump hook for measurements: one line per slot, plus moved/total.
pub(crate) fn dump<'tcx>(tcx: TyCtxt<'tcx>) {
    if !active(tcx) || crate::env_get("PLIRON_REPART_DUMP").is_none() {
        return;
    }
    // `module_codegen` calls this once per slot. The plan is global, so emit
    // it once per rustc process rather than duplicating every row per CGU.
    static EMITTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if EMITTED.set(()).is_err() {
        return;
    }
    let p = plan(tcx);
    tracing::info!(target: "pliron::stats", "repart plan: moved={}/{} slots={} copies={} homes={} nonowner-copies={} linkable={}",
        p.moved, p.movable, p.order.len(), p.copies_added, p.homes.len(), p.home_copies.len(), p.linkable.len());
    let items_dump = crate::env_get("PLIRON_REPART_DUMP").is_some_and(|v| v != "0" && v != "slots");

    // Measurement-only call structure over the final plan. `uses` is
    // queried once per distinct mono item; `rev` then answers the cost
    // model's first structural question for an occurrence in a slot: who
    // here could inline or keep it alive?
    let mut uses: FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>> = FxHashMap::default();
    let mut occ: FxHashMap<MonoItem<'tcx>, usize> = FxHashMap::default();
    if items_dump {
        for name in &p.order {
            let Some(items) = p.by_slot.get(name) else {
                continue;
            };
            for &(item, _) in items {
                *occ.entry(item).or_insert(0) += 1;
                if let MonoItem::Fn(inst) = item {
                    uses.entry(item).or_insert_with(|| {
                        crate::xcgu::used(tcx, inst)
                            .unwrap_or(&[])
                            .iter()
                            .map(|u| u.node)
                            .collect()
                    });
                }
            }
        }
    }
    let mut direct: FxHashMap<MonoItem<'tcx>, FxHashSet<MonoItem<'tcx>>> = FxHashMap::default();
    if items_dump {
        for (&item, _) in uses.iter() {
            let MonoItem::Fn(inst) = item else { continue };
            direct.insert(
                item,
                direct_call_insts(tcx, inst)
                    .into_iter()
                    .map(MonoItem::Fn)
                    .collect(),
            );
        }
    }

    // slot -> callee item -> (all callers, root callers, local-copy callers)
    let mut rev: FxHashMap<String, FxHashMap<MonoItem<'tcx>, (usize, usize, usize)>> =
        FxHashMap::default();
    if items_dump {
        for name in &p.order {
            let Some(items) = p.by_slot.get(name) else {
                continue;
            };
            let r = rev.entry(name.clone()).or_default();
            for &(caller, data) in items {
                let Some(deps) = uses.get(&caller) else {
                    continue;
                };
                for &dep in deps {
                    if dep == caller || !matches!(dep, MonoItem::Fn(_)) {
                        continue;
                    }
                    let e = r.entry(dep).or_default();
                    e.0 += 1;
                    if data.inlined {
                        e.2 += 1;
                    } else {
                        e.1 += 1;
                    }
                }
            }
        }
    }
    // Same triple, but counting only callers where a MIR call/drop edge
    // resolved to the callee. The difference `callers - dcallers` is the
    // address/data-reference side of the graph.
    let mut drev: FxHashMap<String, FxHashMap<MonoItem<'tcx>, (usize, usize, usize)>> =
        FxHashMap::default();
    if items_dump {
        for name in &p.order {
            let Some(items) = p.by_slot.get(name) else {
                continue;
            };
            let r = drev.entry(name.clone()).or_default();
            for &(caller, data) in items {
                let Some(deps) = direct.get(&caller) else {
                    continue;
                };
                for &dep in deps {
                    if dep == caller {
                        continue;
                    }
                    let e = r.entry(dep).or_default();
                    e.0 += 1;
                    if data.inlined {
                        e.2 += 1;
                    } else {
                        e.1 += 1;
                    }
                }
            }
        }
    }

    for name in &p.order {
        let Some(items) = p.by_slot.get(name) else {
            continue;
        };
        let size: usize = items.iter().map(|(_, d)| d.size_estimate).sum();
        tracing::info!(target: "pliron::stats", "repart slot {name}: items={} mir-size={size}", items.len());
        if !items_dump {
            continue;
        }
        for &(item, data) in items {
            let MonoItem::Fn(inst) = item else { continue };
            let sym = tcx.symbol_name(inst).name;
            let role = if p.homes.get(sym) == Some(name) {
                "home"
            } else if p.home_copies.contains(&(name.clone(), sym.to_string())) {
                "nonowner-copy"
            } else if data.inlined {
                "local-copy"
            } else {
                "root"
            };
            let deps = uses.get(&item).map(Vec::as_slice).unwrap_or(&[]);
            let sh = shape(tcx, inst, deps);
            let (callers, root_callers, copy_callers) = rev
                .get(name)
                .and_then(|r| r.get(&item))
                .copied()
                .unwrap_or((0, 0, 0));
            let (dcallers, droot_callers, dcopy_callers) = drev
                .get(name)
                .and_then(|r| r.get(&item))
                .copied()
                .unwrap_or((0, 0, 0));
            tracing::info!(target: "pliron::stats",
                "repart item slot={name} sym={sym} mir={} inlined={} linkage={:?} vis={:?} role={role} occ={} blocks={} stmts={} mcalls={} icalls={} loopy={} uses={} wuses={} callers={} rcallers={} ccallers={} dcallers={} drcallers={} dccallers={} inl={} cold={} glue={} traitimpl={}",
                data.size_estimate, data.inlined, data.linkage, data.visibility,
                occ.get(&item).copied().unwrap_or(1), sh.blocks, sh.stmts, sh.calls,
                sh.indirect_calls, usize::from(sh.loopy), sh.uses, sh.warm_uses,
                callers, root_callers, copy_callers, dcallers, droot_callers, dcopy_callers, sh.inline, usize::from(sh.cold),
                usize::from(sh.drop_glue), usize::from(sh.trait_impl));
        }
    }
}
