//! Backend-owned mono-item slot assignment (`PLIRON_REPART`, default `affinity`).
//!
//! rustc still chooses the CGU count and names. This module treats those as
//! object slots, pins interface/exactly-once items and non-movable roots to
//! their upstream slots, and reassigns movable roots across slots:
//! - `affinity` (default): builds the crate's transitive direct-call and
//!   shared-helper graph, clusters coupled callers/callees (prioritizing
//!   single-caller private functions), internalizes non-exported roots whose
//!   references all land in one slot, drops orphaned upstream `inlined` copies
//!   while restoring direct-call `inlined` helpers and bounded cut-edge
//!   micro-copies, and elects single hidden-external owners for shared copies.
//! - `1`: greedy size-balanced prototype.
//! - `identity`: upstream placement through the repart ownership path.
//! - `0` / `off`: disables repartitioning and falls back to legacy `xcgu`.
//!
//! Incremental builds, `-O0`, wasm, `PLIRON_HOT`, and `PLIRON_DEVIRT` keep the
//! upstream assignment.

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
    /// Symbols promoted `Internal -> External/Hidden` purely for cross-chunk
    /// linking (localized back to local after `ld -r`).
    localize_syms: Vec<String>,
    moved: usize,
    movable: usize,
    copies_added: usize,
}

impl<'tcx> Plan<'tcx> {
    pub(crate) fn slot_order(&self) -> &[String] {
        &self.order
    }
    pub(crate) fn slot_items(&self, slot: &str) -> &[(MonoItem<'tcx>, MonoItemData)] {
        self.by_slot.get(slot).map(Vec::as_slice).unwrap_or(&[])
    }
    pub(crate) fn is_home_copy(&self, slot: &str, sym: &str) -> bool {
        self.home_copies
            .contains(&(slot.to_string(), sym.to_string()))
    }
    pub(crate) fn localize_syms(&self) -> &[String] {
        &self.localize_syms
    }
    pub(crate) fn stats(&self) -> (usize, usize, usize, usize, usize) {
        (
            self.moved,
            self.movable,
            self.copies_added,
            self.homes.len(),
            self.home_copies.len(),
        )
    }
}

pub(crate) fn requested() -> bool {
    crate::env_get("PLIRON_REPART").is_some_and(|v| v != "0" && v != "off")
}

/// Repartitioning is non-incremental and optimization-only: incremental reuse
/// is keyed by upstream CGU names, `-O0` does not inline (so call-graph
/// clustering and cut-edge copies only add overhead), and `PLIRON_HOT`
/// disables cross-CGU reshuffling.
pub(crate) fn active<'tcx>(tcx: TyCtxt<'tcx>) -> bool {
    requested()
        && tcx.sess.opts.optimize != rustc_session::config::OptLevel::No
        && !crate::env_set("PLIRON_HOT")
        && tcx.sess.opts.incremental.is_none()
        && !tcx.sess.target.is_like_wasm
        // Blind devirt has its own upstream-membership promotion table;
        // combining it with planned copies needs a plan-aligned target
        // table rather than another owner. Keep the experiments disjoint.
        && !crate::devirt::enabled()
        && tcx.collect_and_partition_mono_items(()).codegen_units.len() > 1
}

fn movable_root<'tcx>(tcx: TyCtxt<'tcx>, item: MonoItem<'tcx>, data: MonoItemData) -> bool {
    movable_root_ex(tcx, item, data, false, false)
}

fn movable_root_ex<'tcx>(
    tcx: TyCtxt<'tcx>,
    item: MonoItem<'tcx>,
    data: MonoItemData,
    allow_inlined: bool,
    allow_unowned: bool,
) -> bool {
    if (!allow_inlined && data.inlined)
        || !matches!(data.linkage, Linkage::Internal | Linkage::External)
    {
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
    // Only move/promote symbols owned by this crate (`crate_owns_symbol`) when
    // emitting separate objects: upstream concrete items (including lifetime-
    // parameterized ones) and upstream generics instantiated solely over
    // upstream/primitive types can appear with identical symbol names in other
    // crates (tests/xcgulink). In `PLIRON_CHUNK` mode all chunks are `ld -r`
    // merged back into one object and promoted `Internal -> Hidden` symbols
    // are localized with `llvm-objcopy --localize-symbols`, so unowned items
    // can safely move across chunks.
    if !allow_unowned && !crate::xcgu::crate_owns_symbol(tcx, inst) {
        return false;
    }
    let a = tcx.codegen_instance_attrs(inst.def);
    let bad = F::NAKED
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
    // sym -> (root holder, root is already non-Internal, first inlined holder,
    //         holders, any inlined, always-elect, max size)
    let mut h: FxHashMap<String, (Option<String>, bool, Option<String>, u32, bool, bool, usize)> =
        FxHashMap::default();
    for (name, items) in order.iter().zip(slots.iter()) {
        for &(item, data) in items {
            let MonoItem::Fn(inst) = item else { continue };
            // Only instances owned by this crate may become a strong
            // hidden-external home; upstream-only symbols can collide across
            // static `.rlib` archives (tests/xcgulink).
            if !crate::xcgu::crate_owns_symbol(tcx, inst) {
                continue;
            }
            let e = h.entry(tcx.symbol_name(inst).name.to_string()).or_default();
            e.3 += 1;
            e.5 |= matches!(
                inst.def,
                InstanceKind::Shim(rustc_middle::ty::ShimKind::DropGlue(_, _))
            );
            e.6 = e.6.max(data.size_estimate);
            if data.inlined {
                e.2.get_or_insert_with(|| name.clone());
                e.4 = true;
            } else {
                e.0 = Some(name.clone());
                if data.linkage != Linkage::Internal {
                    e.1 = true;
                }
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
            .filter(|(_, (_, _, _, n, any_inlined, _, _))| *any_inlined && *n >= 2)
            .filter_map(|(s, (root, root_ext, inl, _, _, always, size))| {
                root.or(inl).map(|o| (s, o, root_ext, always, size))
            })
            .filter(|(s, owner, root_ext, always, size)| {
                // Keep the established glue/size floor, plus zero-cost homes
                // where an already-external root exists in the owner slot
                // (so surviving cut-edge micro-copies erase back to imports
                // without promoting anything new).
                if *root_ext || *always || *size >= limit {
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
            .map(|(s, owner, _, _, _)| (s, owner))
            .collect()
    } else {
        h.into_iter()
            .filter(|(_, (_, root_ext, _, n, any_inlined, always, size))| {
                *any_inlined && (*root_ext || *always || *size >= limit) && *n >= 2
            })
            .filter_map(|(s, (root, _, inl, _, _, _, _))| root.or(inl).map(|o| (s, o)))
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
    let mut localize_syms: Vec<String> = Vec::new();
    for s in slots.iter() {
        for &(item, data) in s {
            if let MonoItem::Fn(inst) = item
                && data.linkage == Linkage::External
                && data.visibility == Visibility::Hidden
            {
                localize_syms.push(tcx.symbol_name(inst).name.to_string());
            }
        }
    }
    localize_syms.sort();
    localize_syms.dedup();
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
        localize_syms,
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
        let t = &data.terminator;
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

/// Whether `inst`'s MIR body contains a loop (a terminator successor
/// dominating its block). `PLIRON_REPART_CUTPRIV` uses it to keep looped
/// single-caller helpers out: the inliner's `loopeng` guard only sizes
/// callees over 500 ops, and a private 80..160-stmt scan loop merged
/// into its caller's loop makes one register-allocation frame out of
/// two nests (serde_json's `serialize_str` took `format_escaped_str`
/// under `=160` and ran +58M instructions).
fn mir_loopy<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
    let body = tcx.instance_mir(inst.def);
    let doms = body.basic_blocks.dominators();
    for (bb, data) in body.basic_blocks.iter_enumerated() {
        let t = &data.terminator;
        for s in t.successors() {
            if doms.is_reachable(bb) && doms.dominates(s, bb) {
                return true;
            }
        }
    }
    false
}

/// Loop check for a `PLIRON_REPART_CUTPRIV` candidate: the callee's own
/// MIR must be loop-free and so must every call dep small enough to
/// inline into it. serde_json's `format_escaped_str` is itself
/// loop-free — its scan lives in `Iterator::find_map`'s MIR `loop {}`,
/// which only merges into the caller's frame after the callee's own
/// inlining round. A loopy dep too big to inline keeps its loop behind
/// a call boundary either way, so it does not count here.
fn mir_loopy_shallow<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
    mir_loopy(tcx, inst)
        || direct_call_insts(tcx, inst).into_iter().any(|d| {
            d != inst
                && matches!(d.def, InstanceKind::Item(_) | InstanceKind::Shim(_))
                && tcx.is_mir_available(d.def.def_id())
                && tcx.size_estimate(d) <= 160
                && mir_loopy(tcx, d)
        })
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
    // `PLIRON_REPART_FNPTR=1` (opt-in): a call through a constant
    // function pointer is a direct call of that function. core's
    // `quicksort::partition` calls `(const { inst_partition::<T, F>() })(..)`;
    // without this the cut-edge copies never saw `partition_lomuto_*`, and
    // it stayed a call from every sort in another CGU (LLVM inlines it).
    let fnptr = crate::env_is("PLIRON_REPART_FNPTR", "1");
    let mut out = FxHashSet::default();
    for data in body.basic_blocks.iter() {
        let t = &data.terminator;
        match &t.kind {
            mir::TerminatorKind::Call { func, .. } | mir::TerminatorKind::TailCall { func, .. } => {
                let Some(fty) = mono(func.ty(body, tcx)) else {
                    continue;
                };
                if let ty::FnPtr(..) = fty.kind() {
                    if fnptr
                        && let Some(i) = const_fn_ptr(tcx, inst, func, t.source_info.span)
                    {
                        out.insert(i);
                    }
                    continue;
                }
                let ty::FnDef(def_id, args) = fty.kind() else {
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

/// The function a call's constant fn-pointer operand points at, if it
/// evaluates to one (an inline `const` block or a promoted function item).
fn const_fn_ptr<'tcx>(
    tcx: TyCtxt<'tcx>,
    inst: Instance<'tcx>,
    func: &mir::Operand<'tcx>,
    span: rustc_span::Span,
) -> Option<Instance<'tcx>> {
    use rustc_middle::mir::interpret::{GlobalAlloc, Scalar};
    let mir::Operand::Constant(c) = func else {
        return None;
    };
    let env = ty::TypingEnv::fully_monomorphized();
    let k = inst
        .try_instantiate_mir_and_normalize_erasing_regions(tcx, env, ty::EarlyBinder::bind(tcx, c.const_))
        .ok()?;
    let mir::ConstValue::Scalar(Scalar::Ptr(p, _)) = k.eval(tcx, env, span).ok()? else {
        return None;
    };
    match tcx.global_alloc(p.provenance.alloc_id()) {
        GlobalAlloc::Function { instance } => Some(instance),
        _ => None,
    }
}

/// Add the local-copy closure each destination slot needs. Upstream's
/// `inlined` copies are placed for the upstream partition; moving a root can
/// carry references into a slot that never needed those copies before. This
/// is the backend-owned copy decision in miniature: a missing non-linkable
/// body is copied here when copies are semantics-preserving, and movement is
/// abandoned when one cannot be represented safely.
fn add_copy_closure<'tcx>(
    tcx: TyCtxt<'tcx>,
    crate_items: &FxHashMap<MonoItem<'tcx>, MonoItemData>,
    slots: &mut [Vec<(MonoItem<'tcx>, MonoItemData)>],
    copies_added: &mut usize,
    max_copy_size: Option<usize>,
) -> bool {
    let mut linkable: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    for s in slots.iter() {
        for &(item, data) in s {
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
                    // Items absent from all CGUs in this crate (`!crate_items`)
                    // were excluded by rustc's collector because they are
                    // already defined and linkable in an upstream crate / extern.
                    if !crate::xcgu::needs_body(tcx, &need)
                        || !crate_items.contains_key(&need)
                        || present.contains(&need)
                        || linkable.contains(&need)
                    {
                        continue;
                    }
                    if max_copy_size.is_some_and(|limit| crate_items[&need].size_estimate > limit) {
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
                    let mut data = crate_items[&need];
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

/// Walk a static's evaluated initializer (including nested memory allocations
/// and vtables) to find all functions it references. Returns `None` if the
/// initializer cannot be evaluated or contains an unhandled global allocation,
/// in which case callers fall back conservatively for that slot.
fn static_referenced_fns<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: rustc_hir::def_id::DefId,
) -> Option<FxHashSet<MonoItem<'tcx>>> {
    use rustc_middle::mir::interpret::{AllocId, ConstAllocation, GlobalAlloc};
    let root = tcx.eval_static_initializer(def_id).ok()?;
    let mut out: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    let mut seen: FxHashSet<AllocId> = FxHashSet::default();
    let mut work: Vec<ConstAllocation<'tcx>> = vec![root];
    while let Some(alloc) = work.pop() {
        for (_, prov) in alloc.inner().provenance().ptrs().iter() {
            let id = prov.alloc_id();
            if !seen.insert(id) {
                continue;
            }
            match tcx.global_alloc(id) {
                GlobalAlloc::Function { instance } => {
                    out.insert(MonoItem::Fn(instance));
                }
                GlobalAlloc::Memory(a) => work.push(a),
                GlobalAlloc::VTable(ty, dyn_ty) => {
                    let vid = tcx.vtable_allocation((
                        ty,
                        dyn_ty
                            .principal()
                            .map(|p| tcx.instantiate_bound_regions_with_erased(p)),
                    ));
                    if seen.insert(vid) {
                        work.push(tcx.global_alloc(vid).unwrap_memory());
                    }
                }
                GlobalAlloc::Static(_) | GlobalAlloc::TypeId { .. } => {}
                #[allow(unreachable_patterns)]
                _ => return None,
            }
        }
    }
    Some(out)
}

struct AffinityUf {
    parent: Vec<usize>,
    size: Vec<usize>,
    pin: Vec<Option<usize>>,
}

impl AffinityUf {
    fn new(sizes: Vec<usize>, pins: Vec<Option<usize>>) -> Self {
        let n = sizes.len();
        Self {
            parent: (0..n).collect(),
            size: sizes,
            pin: pins,
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) -> usize {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return ra;
        }
        let (keep, drop) = if ra < rb { (ra, rb) } else { (rb, ra) };
        self.parent[drop] = keep;
        self.size[keep] = self.size[keep].saturating_add(self.size[drop]);
        if self.pin[keep].is_none() {
            self.pin[keep] = self.pin[drop];
        }
        keep
    }
}

/// Call-graph-affinity repartitioning (`PLIRON_REPART=affinity`).
///
/// Unlike the naive load-scattering prototype (which splits callers from
/// callees across slots and forces copy-closure/object bloat), this builds the
/// crate's direct-call and shared-callee graph, agglomeratively clusters
/// coupled callers and callees under a balanced per-slot size cap, drops
/// orphaned upstream `inlined` copies, promotes moved `Internal` roots only
/// when another slot actually references them, and adds bounded direct-call
/// cut-edge micro-copies (`PLIRON_REPART_CUTCOPY`, default 80 MIR stmts) for
/// tiny hot callees that remain split across slots.
/// Build a backend-internal chunk plan for a single CGU's mono items across
/// `k` synthetic slots (`{cgu_name}.chunk0..k`). All items start in slot 0 so
/// pinned statics, global asm, entry points, and non-movable roots remain
/// co-located there while movable roots are affinity-clustered and balanced
/// across all `k` slots. When `allow_unowned` is true (caller will localize
/// `plan.localize_syms()` in the merged object via `llvm-objcopy`), `inlined`
/// and `!crate_owns_symbol` `Internal` items in this single-CGU crate are also
/// treated as movable roots so crates dominated by generic instantiations
/// (`literate-mls`, `literate-eval-gen`) split evenly instead of pinning them
/// in chunk 0. Returns `None` if copy closure cannot be represented.
pub(crate) fn chunk_plan<'tcx>(
    tcx: TyCtxt<'tcx>,
    cgu_name: &str,
    mut items: Vec<(MonoItem<'tcx>, MonoItemData)>,
    k: usize,
    allow_unowned: bool,
) -> Option<Plan<'tcx>> {
    if k <= 1 || items.is_empty() {
        return None;
    }
    let mut orig_internal: FxHashSet<String> = FxHashSet::default();
    if allow_unowned {
        for &mut (item, ref mut data) in &mut items {
            if let MonoItem::Fn(inst) = item
                && data.linkage == Linkage::Internal
            {
                orig_internal.insert(tcx.symbol_name(inst).name.to_string());
                // In a single-CGU crate, `data.inlined` marks generic/inline
                // items unique to this CGU rather than duplicates from sibling
                // CGUs; treating them as roots avoids dumping the whole crate
                // into chunk 0 (mls had only 44/9,212 movable roots otherwise).
                if data.inlined {
                    data.inlined = false;
                }
            }
        }
    }
    let order: Vec<String> = (0..k).map(|i| format!("{cgu_name}.chunk{i}")).collect();
    let mut input_slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = vec![Vec::new(); k];
    input_slots[0] = items;
    let dead_cgus = vec![false; k];
    let mut p = build_affinity_plan_from(tcx, order, input_slots, &dead_cgus, allow_unowned)?;
    // Only localize symbols that *we* promoted from `Internal` to
    // `External/Hidden` (never touch intentionally exported or hidden symbols).
    p.localize_syms.retain(|s| orig_internal.contains(s));
    Some(p)
}

fn build_affinity_plan<'tcx>(tcx: TyCtxt<'tcx>) -> Plan<'tcx> {
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    let order: Vec<String> = parts
        .iter()
        .map(|p| p.name().as_str().to_string())
        .collect();
    let dead_cgus: Vec<bool> = parts
        .iter()
        .map(|p| p.is_code_coverage_dead_code_cgu())
        .collect();
    let input_slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = parts
        .iter()
        .map(|p| p.items().iter().map(|(&i, &d)| (i, d)).collect())
        .collect();
    build_affinity_plan_from(tcx, order.clone(), input_slots, &dead_cgus, false).unwrap_or_else(
        || {
            tracing::info!(target: "pliron::stats",
                "repart(affinity): copy closure cannot be represented; using upstream placement");
            let movable_len = parts
                .iter()
                .filter(|p| !p.is_code_coverage_dead_code_cgu())
                .flat_map(|p| p.items().iter())
                .filter(|&(&i, &d)| !d.inlined && movable_root(tcx, i, d))
                .count();
            finish_plan(tcx, order, identity_slots(tcx, parts), 0, movable_len, 0)
        },
    )
}

fn build_affinity_plan_from<'tcx>(
    tcx: TyCtxt<'tcx>,
    order: Vec<String>,
    input_slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>>,
    dead_cgus: &[bool],
    chunk_all_roots: bool,
) -> Option<Plan<'tcx>> {
    let n = order.len();

    let mut pinned_nonfn: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = vec![Vec::new(); n];
    let mut upstream_inlined: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = vec![Vec::new(); n];
    let mut was_upstream_inlined: FxHashMap<MonoItem<'tcx>, MonoItemData> = FxHashMap::default();
    let mut known_data: FxHashMap<MonoItem<'tcx>, MonoItemData> = FxHashMap::default();

    struct Root<'tcx> {
        item: MonoItem<'tcx>,
        data: MonoItemData,
        orig: usize,
        pinned: Option<usize>,
        sym: String,
        inline: u8,
        cold: bool,
        size: usize,
    }
    let mut roots: Vec<Root<'tcx>> = Vec::new();
    let mut root_id: FxHashMap<MonoItem<'tcx>, usize> = FxHashMap::default();
    let mut opaque_slot = vec![false; n];
    let mut static_refs: Vec<FxHashSet<MonoItem<'tcx>>> = vec![FxHashSet::default(); n];
    let mut internal_nonfn_slot: FxHashMap<MonoItem<'tcx>, usize> = FxHashMap::default();

    for (pi, items) in input_slots.into_iter().enumerate() {
        let dead_cgu = dead_cgus[pi];
        for (item, data) in items {
            known_data.entry(item).or_insert(data);
            if data.inlined && !dead_cgu {
                upstream_inlined[pi].push((item, data));
                was_upstream_inlined.entry(item).or_insert(data);
                continue;
            }
            let MonoItem::Fn(inst) = item else {
                pinned_nonfn[pi].push((item, data));
                if data.linkage == Linkage::Internal {
                    internal_nonfn_slot.insert(item, pi);
                }
                match item {
                    MonoItem::Static(def_id) => {
                        if let Some(fns) = static_referenced_fns(tcx, def_id) {
                            static_refs[pi].extend(fns);
                        } else {
                            opaque_slot[pi] = true;
                        }
                    }
                    MonoItem::GlobalAsm(_) => opaque_slot[pi] = true,
                    MonoItem::Fn(_) => unreachable!(),
                }
                continue;
            };
            let pinned = if dead_cgu
                || !movable_root_ex(tcx, item, data, chunk_all_roots, chunk_all_roots)
            {
                Some(pi)
            } else {
                None
            };
            let a = tcx.codegen_instance_attrs(inst.def);
            let inline = match a.inline {
                InlineAttr::Hint => 1,
                InlineAttr::Always | InlineAttr::Force { .. } => 2,
                InlineAttr::Never => 3,
                _ => 0,
            };
            let cold = a.flags.contains(F::COLD);
            let id = roots.len();
            root_id.insert(item, id);
            roots.push(Root {
                item,
                data,
                orig: pi,
                pinned,
                sym: sym(tcx, item),
                inline,
                cold,
                size: data.size_estimate.max(1),
            });
        }
    }

    let num_roots = roots.len();

    // Collect direct calls and `used` dependencies transitively through
    // `inlined: true` wrappers (e.g. `SplitWhitespace::count -> fold ->
    // IsNotEmpty::call_mut`, `vec! -> from_elem -> Vec::extend_with`).
    // Each unique `inlined` helper is scanned at most once.
    let mut inlined_direct_cache: FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>> =
        FxHashMap::default();
    let mut inlined_used_cache: FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>> =
        FxHashMap::default();
    let get_direct = |item: MonoItem<'tcx>,
                      cache: &mut FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>>|
     -> Vec<MonoItem<'tcx>> {
        if let Some(v) = cache.get(&item) {
            return v.clone();
        }
        let v: Vec<MonoItem<'tcx>> = match item {
            MonoItem::Fn(inst) => direct_call_insts(tcx, inst)
                .into_iter()
                .map(MonoItem::Fn)
                .collect(),
            _ => Vec::new(),
        };
        cache.insert(item, v.clone());
        v
    };
    let get_used = |item: MonoItem<'tcx>,
                    cache: &mut FxHashMap<MonoItem<'tcx>, Vec<MonoItem<'tcx>>>|
     -> Vec<MonoItem<'tcx>> {
        if let Some(v) = cache.get(&item) {
            return v.clone();
        }
        let v: Vec<MonoItem<'tcx>> = match item {
            MonoItem::Fn(inst) => crate::xcgu::used(tcx, inst)
                .unwrap_or(&[])
                .iter()
                .map(|x| x.node)
                .filter(|m| crate::xcgu::needs_body(tcx, m))
                .collect(),
            _ => Vec::new(),
        };
        cache.insert(item, v.clone());
        v
    };

    let mut root_direct: Vec<FxHashSet<MonoItem<'tcx>>> = Vec::with_capacity(num_roots);
    let mut root_used: Vec<Vec<MonoItem<'tcx>>> = Vec::with_capacity(num_roots);
    let mut direct_in_deg = vec![0usize; num_roots];
    let mut used_in_deg = vec![0usize; num_roots];
    let mut inlined_callers: FxHashMap<MonoItem<'tcx>, Vec<usize>> = FxHashMap::default();

    for u in 0..num_roots {
        let r_item = roots[u].item;
        // Transitive direct calls through `inlined: true` intermediates.
        let mut dset: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        let mut seen_inl: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        let mut work: Vec<MonoItem<'tcx>> = get_direct(r_item, &mut inlined_direct_cache);
        while let Some(callee) = work.pop() {
            if let Some(&v) = root_id.get(&callee) {
                if v != u && dset.insert(callee) {
                    direct_in_deg[v] += 1;
                }
            } else if known_data.get(&callee).is_some_and(|d| d.inlined)
                && seen_inl.insert(callee)
            {
                inlined_callers.entry(callee).or_default().push(u);
                work.extend(get_direct(callee, &mut inlined_direct_cache));
            }
        }

        // Transitive `used` dependencies through `inlined: true` intermediates
        // so `foreign_ref` never misses a reference from an `inlined` copy to
        // a moved `Internal` root, and any root referencing a local `Internal`
        // static/global-asm is pinned to that static's slot.
        let mut uset: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        let mut seen_u: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        let mut uwork: Vec<MonoItem<'tcx>> = get_used(r_item, &mut inlined_used_cache);
        while let Some(dep) = uwork.pop() {
            if let Some(&ps) = internal_nonfn_slot.get(&dep) {
                if roots[u].pinned.is_none() {
                    roots[u].pinned = Some(ps);
                }
            } else if let Some(&v) = root_id.get(&dep) {
                if v != u && uset.insert(dep) {
                    used_in_deg[v] += 1;
                }
            } else if known_data.get(&dep).is_some_and(|d| d.inlined) && seen_u.insert(dep) {
                uwork.extend(get_used(dep, &mut inlined_used_cache));
            }
        }

        root_direct.push(dset);
        root_used.push(uset.into_iter().collect());
    }
    let movable_len = roots.iter().filter(|r| r.pinned.is_none()).count();

    // Authoritative set of symbols exported outside this crate (non-generic
    // reachable items + `-C share-generics` exported generics). Any movable
    // root outside this set that ends up with zero cross-slot references can
    // be internalized back to `Linkage::Internal`, recovering `cgu=1`-style
    // dead-fn elimination and intra-CGU ABI optimization.
    let mut exported_syms: FxHashSet<String> = FxHashSet::default();
    for &(esym, _) in tcx.exported_non_generic_symbols(rustc_hir::def_id::LOCAL_CRATE) {
        exported_syms.insert(esym.symbol_name_for_local_instance(tcx).name.to_string());
    }
    for &(esym, _) in tcx.exported_generic_symbols(rustc_hir::def_id::LOCAL_CRATE) {
        exported_syms.insert(esym.symbol_name_for_local_instance(tcx).name.to_string());
    }
    let single_caller_priv: Vec<bool> = (0..num_roots)
        .map(|v| {
            direct_in_deg[v] == 1
                && used_in_deg[v] <= 1
                && !exported_syms.contains(&roots[v].sym)
                && movable_root_ex(
                    tcx,
                    roots[v].item,
                    roots[v].data,
                    chunk_all_roots,
                    chunk_all_roots,
                )
        })
        .collect();

    // `PLIRON_REPART_STABLE=1` (chunk mode, `PLIRON_CHUNK`): a plan that an
    // edit changes only near the edit, so the CGU tier (`cgucache.rs`)
    // still finds the other chunks (see the assignment below). Edge
    // weights, clustering and loads count each size rounded up to a step of
    // an eighth of its top bit (100 and 101 both count 104), and the caps
    // come from the total of those rounded up to 1/64..1/32 of it: a size
    // change of a few ops then seldom moves a union's outcome, which would
    // send the cluster's neighbours into other clusters. Not in affinity
    // mode (many CGUs): every stable placement tried there cost code size
    // or parallelism (`docs/history/2026-12-25-cgu-tier.md` §4).
    let stable = chunk_all_roots && n > 1 && pliron_cfg::env_is("PLIRON_REPART_STABLE", "1");
    let qsize = |x: usize| -> usize {
        if !stable || x < 8 {
            return x;
        }
        let q = (x.next_power_of_two() / 8).max(1);
        x.div_ceil(q) * q
    };

    // Build weighted undirected affinity edges between roots.
    let mut edge_map: FxHashMap<(usize, usize), usize> = FxHashMap::default();
    let mut add_edge = |a: usize, b: usize, w: usize| {
        if a == b || w == 0 {
            return;
        }
        let key = if a < b { (a, b) } else { (b, a) };
        *edge_map.entry(key).or_insert(0) += w;
    };

    for u in 0..num_roots {
        for &callee in &root_direct[u] {
            let Some(&v) = root_id.get(&callee) else {
                continue;
            };
            if v == u {
                continue;
            }
            let w = if single_caller_priv[v] && roots[v].inline != 3 {
                // Single-caller private function: reuniting it with its sole
                // caller enables internalization + inlining + dead-fn erasure.
                4_000
            } else {
                let vsize = qsize(roots[v].size);
                let base = if roots[v].inline == 2 || vsize <= 80 {
                    2_000
                } else if roots[v].inline != 3 && vsize <= 200 {
                    800
                } else if roots[v].inline != 3 {
                    200
                } else {
                    40
                };
                let mut w = (base / direct_in_deg[v].max(1)).max(1);
                if roots[v].data.linkage == Linkage::Internal {
                    w = w.saturating_mul(2);
                }
                w
            };
            add_edge(u, v, w);
        }
        for &dep in &root_used[u] {
            let Some(&v) = root_id.get(&dep) else {
                continue;
            };
            if v == u || root_direct[u].contains(&dep) {
                continue;
            }
            let w = (25 / used_in_deg[v].max(1)).max(1);
            add_edge(u, v, w);
        }
    }

    // Co-locate roots that share medium/large `inlined` helpers (e.g.
    // hashbrown probe loops) so those generics are lowered in one slot rather
    // than duplicated across several.
    for (helper, mut callers) in inlined_callers {
        callers.sort_unstable();
        callers.dedup();
        let deg = callers.len();
        if !(2..=8).contains(&deg) {
            continue;
        }
        let h_size = qsize(known_data.get(&helper).map_or(0, |d| d.size_estimate));
        if h_size < 15 {
            continue;
        }
        let w = (h_size.min(200) * 4 / deg).max(1);
        for pair in callers.windows(2) {
            add_edge(pair[0], pair[1], w);
        }
    }

    // Initialize Union-Find: merge pinned roots sharing the same fixed slot.
    let mut uf = AffinityUf::new(
        roots.iter().map(|r| qsize(r.size)).collect(),
        roots.iter().map(|r| r.pinned).collect(),
    );
    let mut slot_rep: Vec<Option<usize>> = vec![None; n];
    for u in 0..num_roots {
        if let Some(pi) = roots[u].pinned {
            if let Some(rep) = slot_rep[pi] {
                slot_rep[pi] = Some(uf.union(rep, u));
            } else {
                slot_rep[pi] = Some(u);
            }
        }
    }
    // Add static-referenced roots as strong affinity to the static's slot when
    // that slot already has a pinned root.
    for pi in 0..n {
        if let Some(rep) = slot_rep[pi] {
            for &fn_item in &static_refs[pi] {
                if let Some(&v) = root_id.get(&fn_item) {
                    add_edge(rep, v, 500);
                }
            }
        }
    }

    let total_size: usize = roots.iter().map(|r| qsize(r.size)).sum();
    let total_size = if stable {
        let q = (total_size / 64).next_power_of_two().max(1);
        total_size.div_ceil(q) * q
    } else {
        total_size
    };
    let min_cap = crate::env_get("PLIRON_REPART_MINCAP")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_200usize);
    let cap = if chunk_all_roots {
        (total_size.saturating_mul(105) / (100 * n.max(1))).max(min_cap)
    } else {
        (total_size.saturating_mul(115) / (100 * n.max(1))).max(min_cap)
    };
    let tiny_cap = if chunk_all_roots {
        cap.saturating_mul(110) / 100
    } else {
        cap.saturating_mul(135) / 100
    };
    let single_cap = if chunk_all_roots {
        cap.saturating_mul(120) / 100
    } else {
        cap.saturating_mul(160) / 100
    };

    let mut edges: Vec<(usize, usize, usize)> = edge_map
        .into_iter()
        .map(|((a, b), w)| (a, b, w))
        .collect();
    edges.sort_by(|&(a1, b1, w1), &(a2, b2, w2)| {
        w2.cmp(&w1)
            .then_with(|| roots[a1].sym.cmp(&roots[a2].sym))
            .then_with(|| roots[b1].sym.cmp(&roots[b2].sym))
    });

    for &(a, b, w) in &edges {
        let ra = uf.find(a);
        let rb = uf.find(b);
        if ra == rb {
            continue;
        }
        if let (Some(pa), Some(pb)) = (uf.pin[ra], uf.pin[rb])
            && pa != pb
        {
            continue;
        }
        let merged_size = uf.size[ra].saturating_add(uf.size[rb]);
        let limit = if w >= 4_000 {
            single_cap
        } else if w >= 1_000 && uf.size[ra].min(uf.size[rb]) <= 80 {
            tiny_cap
        } else {
            cap
        };
        if merged_size <= limit {
            uf.union(ra, rb);
        }
    }

    // Group roots into their final clusters.
    let mut cluster_members: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for u in 0..num_roots {
        cluster_members.entry(uf.find(u)).or_default().push(u);
    }

    // Compute slot loads from pinned clusters and non-fn pinned items.
    let mut loads: Vec<usize> = pinned_nonfn
        .iter()
        .map(|s| s.iter().map(|(_, d)| d.size_estimate).sum())
        .collect();
    let mut root_slot = vec![0usize; num_roots];
    let mut unpinned_clusters: Vec<(usize, usize, String)> = Vec::new();

    for (&rep, members) in &cluster_members {
        if let Some(pi) = uf.pin[rep] {
            loads[pi] = loads[pi].saturating_add(uf.size[rep]);
            for &u in members {
                root_slot[u] = pi;
            }
        } else {
            let first_sym = members
                .iter()
                .map(|&u| roots[u].sym.as_str())
                .min()
                .unwrap_or("")
                .to_string();
            unpinned_clusters.push((rep, uf.size[rep], first_sym));
        }
    }

    // Build adjacency list over roots for slot-affinity tie-breaking during LPT.
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); num_roots];
    for &(a, b, w) in &edges {
        adj[a].push((b, w));
        adj[b].push((a, w));
    }
    let mut placed = vec![false; num_roots];
    for (&rep, members) in &cluster_members {
        if uf.pin[rep].is_some() {
            for &u in members {
                placed[u] = true;
            }
        }
    }

    unpinned_clusters.sort_by(|(r1, s1, n1), (r2, s2, n2)| {
        s2.cmp(s1).then_with(|| n1.cmp(n2)).then_with(|| r1.cmp(r2))
    });

    let assign_cap = if chunk_all_roots {
        cap
    } else {
        cap.saturating_mul(125) / 100
    };
    if stable {
        // Stable placement (`PLIRON_REPART_STABLE=1`, chunk mode). The
        // clusters, in key order (a member's def path; a cluster with no item
        // of this crate sorts right after the cluster of this crate it has
        // the strongest edges to, as slot affinity would have placed it),
        // are cut into ranges that fill each chunk to an equal load, chunk 0
        // (the input slot: pinned items) first. A cut sits at the cluster
        // with the smallest hash of its key within a quarter of a chunk of
        // the ideal position, so a cluster that grows or shrinks moves no cut
        // unless that minimum leaves the window, and chunks are numbered in
        // key order (a chunk's index is its xfacts ordinal). Slot affinity is
        // not used: the union-find clusters still hold the strong edges.
        use std::hash::{Hash, Hasher};
        let left: Vec<(usize, usize, String)> = std::mem::take(&mut unpinned_clusters);
        let own: FxHashMap<usize, (String, bool)> = left
            .iter()
            .map(|&(rep, _, _)| {
                let ms = &cluster_members[&rep];
                let key = ms
                    .iter()
                    .map(|&u| {
                        ty::print::with_no_trimmed_paths!(format!(
                            "{}\u{0}{}",
                            roots[u].item, roots[u].sym
                        ))
                    })
                    .min()
                    .unwrap_or_default();
                let local = ms.iter().any(|&u| match roots[u].item {
                    MonoItem::Fn(inst) => inst.def_id().is_local(),
                    MonoItem::Static(d) => d.is_local(),
                    MonoItem::GlobalAsm(_) => true,
                });
                (rep, (key, local))
            })
            .collect();
        let per = (loads.iter().sum::<usize>() + left.iter().map(|c| c.1).sum::<usize>()) / n;
        let mut assign: Vec<(usize, usize)> = Vec::new();
        let mut nbr: FxHashMap<usize, FxHashMap<usize, usize>> = FxHashMap::default();
        for &(a, b, w) in &edges {
            let (ra, rb) = (uf.find(a), uf.find(b));
            if ra == rb {
                continue;
            }
            for (x, y) in [(ra, rb), (rb, ra)] {
                if own.get(&x).is_some_and(|o| !o.1) && own.get(&y).is_some_and(|o| o.1) {
                    *nbr.entry(x).or_default().entry(y).or_default() += w;
                }
            }
        }
        let mut cl: Vec<(String, usize, usize)> = left
            .iter()
            .map(|&(rep, csize, _)| {
                let k = &own[&rep].0;
                let key = match nbr.get(&rep).and_then(|m| {
                    m.iter().max_by(|a, b| a.1.cmp(b.1).then_with(|| own[b.0].0.cmp(&own[a.0].0)))
                }) {
                    Some((&y, _)) => format!("{}\u{1}{k}", own[&y].0),
                    None => k.clone(),
                };
                (key, csize, rep)
            })
            .collect();
        cl.sort();
        let utotal: usize = cl.iter().map(|c| c.1).sum();
        let w = (per / 4).max(1);
        let mut start = Vec::with_capacity(cl.len());
        let mut acc = 0usize;
        for c in &cl {
            start.push(acc);
            acc += c.1;
        }
        let hk: Vec<u64> = cl
            .iter()
            .map(|c| {
                let mut h = rustc_hash::FxHasher::default();
                c.0.hash(&mut h);
                h.finish()
            })
            .collect();
        // cuts[i]: the first cluster of chunk i.
        let mut cuts = vec![0usize; n];
        let mut want = 0usize;
        for i in 1..n {
            want = (want + per.saturating_sub(loads[i - 1])).min(utotal);
            let lo = cuts[i - 1];
            let pick = (lo..cl.len())
                .filter(|&k| start[k] + w >= want && start[k] <= want + w)
                .min_by_key(|&k| (hk[k], k))
                .unwrap_or_else(|| {
                    (lo..cl.len())
                        .min_by_key(|&k| start[k].abs_diff(want))
                        .unwrap_or(cl.len())
                });
            cuts[i] = pick.max(lo);
        }
        let mut r = 0usize;
        for (k, c) in cl.iter().enumerate() {
            while r + 1 < n && cuts[r + 1] <= k {
                r += 1;
            }
            loads[r] = loads[r].saturating_add(c.1);
            assign.push((c.2, r));
        }
        for (rep, dst) in assign {
            for &u in &cluster_members[&rep] {
                root_slot[u] = dst;
                placed[u] = true;
            }
        }
    }
    for (rep, csize, _) in unpinned_clusters {
        let members = &cluster_members[&rep];
        let mut slot_aff = vec![0usize; n];
        for &u in members {
            for &(nb, w) in &adj[u] {
                if placed[nb] {
                    slot_aff[root_slot[nb]] = slot_aff[root_slot[nb]].saturating_add(w);
                }
            }
            for pi in 0..n {
                if static_refs[pi].contains(&roots[u].item) {
                    slot_aff[pi] = slot_aff[pi].saturating_add(500);
                }
            }
        }
        // Prefer the highest-affinity slot that stays within `assign_cap`;
        // otherwise pick the globally least-loaded slot (breaking ties by
        // affinity, then slot index).
        let dst = (0..n)
            .filter(|&i| loads[i].saturating_add(csize) <= assign_cap && slot_aff[i] > 0)
            .max_by(|&a, &b| {
                slot_aff[a]
                    .cmp(&slot_aff[b])
                    .then_with(|| loads[b].cmp(&loads[a]))
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or_else(|| {
                (0..n)
                    .min_by(|&a, &b| {
                        loads[a]
                            .cmp(&loads[b])
                            .then_with(|| slot_aff[b].cmp(&slot_aff[a]))
                            .then_with(|| a.cmp(&b))
                    })
                    .unwrap_or(0)
            });
        loads[dst] = loads[dst].saturating_add(csize);
        for &u in members {
            root_slot[u] = dst;
            placed[u] = true;
        }
    }

    // `PLIRON_TRACE=pliron::repartplan=debug`: one line per root (slot,
    // size, pinned, symbol, its cluster's representative, edge count), to
    // diff two builds' plans.
    if tracing::enabled!(target: "pliron::repartplan", tracing::Level::DEBUG) {
        for u in 0..num_roots {
            let r = uf.find(u);
            tracing::debug!(target: "pliron::repartplan", "repartplan {} {} {} {} {} {}",
                root_slot[u], roots[u].size, roots[u].pinned.is_some() as u8, roots[u].sym,
                roots[r].sym, adj[u].len());
        }
    }

    // Assemble slots: pinned non-fn items, assigned roots, and static-needed
    // upstream `inlined` items (dropping orphaned upstream `inlined` copies).
    let mut slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = pinned_nonfn;
    let mut moved = 0usize;
    for u in 0..num_roots {
        let dst = root_slot[u];
        if roots[u].pinned.is_none() && dst != roots[u].orig {
            moved += 1;
        }
        slots[dst].push((roots[u].item, roots[u].data));
    }
    for pi in 0..n {
        if opaque_slot[pi] {
            let mut present: FxHashSet<MonoItem<'tcx>> =
                slots[pi].iter().map(|&(it, _)| it).collect();
            for &(item, data) in &upstream_inlined[pi] {
                if present.insert(item) {
                    slots[pi].push((item, data));
                }
            }
        } else if !static_refs[pi].is_empty() {
            let mut present: FxHashSet<MonoItem<'tcx>> =
                slots[pi].iter().map(|&(it, _)| it).collect();
            for &fn_item in &static_refs[pi] {
                if !root_id.contains_key(&fn_item)
                    && let Some(&data) = known_data.get(&fn_item)
                    && data.inlined
                    && present.insert(fn_item)
                {
                    slots[pi].push((fn_item, data));
                }
            }
        }
    }

    // Restore rustc's own `inlined: true` copies for directly-called items into
    // whichever slot their callers actually landed in. In `-C share-generics`
    // library crates, generic `#[inline]` methods (e.g. `SmallVec::index`,
    // `Vec::push`, `ZipImpl::new`) have one `External`/`WeakODR` canonical root
    // in one CGU and `inlined: true` copies in every calling CGU. Dropping the
    // `inlined` copies without re-materializing them on direct-call edges turns
    // every cross-CGU call to those `#[inline]` generics into an out-of-line
    // call. Address/vtable-only references (like `Debug::fmt` in vtables) are
    // intentionally skipped when a linkable root exists, and any surviving
    // restored copy is erased back to an import by `apply_ownership::home_copies`.
    for su in 0..n {
        let mut present: FxHashSet<MonoItem<'tcx>> =
            slots[su].iter().map(|&(it, _)| it).collect();
        let mut i = 0;
        while i < slots[su].len() {
            let cur = slots[su][i].0;
            i += 1;
            if !matches!(cur, MonoItem::Fn(_)) {
                continue;
            }
            for callee in get_direct(cur, &mut inlined_direct_cache) {
                if present.contains(&callee) || !crate::xcgu::needs_body(tcx, &callee) {
                    continue;
                }
                let Some(&inl_data) = was_upstream_inlined.get(&callee) else {
                    continue;
                };
                let MonoItem::Fn(inst) = callee else {
                    continue;
                };
                if !copyable_required(tcx, inst) {
                    continue;
                }
                let is_never = matches!(
                    tcx.codegen_instance_attrs(inst.def).inline,
                    InlineAttr::Never
                );
                let has_linkable_root = root_id
                    .get(&callee)
                    .is_some_and(|&v| roots[v].data.linkage != Linkage::Internal);
                if is_never && has_linkable_root {
                    continue;
                }
                let mut d = inl_data;
                d.inlined = true;
                d.linkage = Linkage::Internal;
                d.visibility = Visibility::Default;
                present.insert(callee);
                slots[su].push((callee, d));
            }
        }
    }

    // Minimal promotion of `Internal` roots: only promote an `Internal` root
    // in slot `dst` to `External/Hidden` if at least one OTHER slot references
    // it (via any item in another slot, a root's transitive `used` set, a
    // `Static`, or an opaque slot).
    let mut foreign_ref = vec![false; num_roots];
    for (su, s) in slots.iter().enumerate() {
        for &(item, _) in s {
            if !matches!(item, MonoItem::Fn(_)) {
                continue;
            }
            for dep in get_used(item, &mut inlined_used_cache) {
                if let Some(&v) = root_id.get(&dep)
                    && root_slot[v] != su
                {
                    foreign_ref[v] = true;
                }
            }
            for callee in get_direct(item, &mut inlined_direct_cache) {
                if let Some(&v) = root_id.get(&callee)
                    && root_slot[v] != su
                {
                    foreign_ref[v] = true;
                }
            }
        }
    }
    for u in 0..num_roots {
        let su = root_slot[u];
        for &dep in &root_used[u] {
            if let Some(&v) = root_id.get(&dep)
                && root_slot[v] != su
            {
                foreign_ref[v] = true;
            }
        }
        for &callee in &root_direct[u] {
            if let Some(&v) = root_id.get(&callee)
                && root_slot[v] != su
            {
                foreign_ref[v] = true;
            }
        }
    }
    for pi in 0..n {
        if opaque_slot[pi] {
            for u in 0..num_roots {
                if roots[u].orig == pi && root_slot[u] != pi {
                    foreign_ref[u] = true;
                }
            }
        } else {
            for &fn_item in &static_refs[pi] {
                if let Some(&v) = root_id.get(&fn_item)
                    && root_slot[v] != pi
                {
                    foreign_ref[v] = true;
                }
            }
        }
    }

    for (su, s) in slots.iter().enumerate() {
        for &(item, _) in s {
            if let Some(&v) = root_id.get(&item)
                && root_slot[v] != su
            {
                foreign_ref[v] = true;
            }
        }
    }

    let any_opaque = opaque_slot.iter().any(|&b| b);
    let do_internalize = !any_opaque && !crate::env_is("PLIRON_REPART_INTERNALIZE", "0");
    let prune_fref = !any_opaque && crate::env_is("PLIRON_REPART_PRUNE_FREF", "1");
    let mut promoted_hidden = vec![false; num_roots];
    let mut internalized = 0usize;
    let mut linkable_items: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    for s in slots.iter_mut() {
        for &mut (item, ref mut data) in s.iter_mut() {
            if let Some(&u) = root_id.get(&item)
                && !data.inlined
            {
                if data.linkage == Linkage::Internal && foreign_ref[u] {
                    data.linkage = Linkage::External;
                    data.visibility = Visibility::Hidden;
                    promoted_hidden[u] = true;
                } else if do_internalize
                    && data.linkage == Linkage::External
                    && !foreign_ref[u]
                    && !exported_syms.contains(&roots[u].sym)
                    && movable_root_ex(tcx, item, *data, chunk_all_roots, chunk_all_roots)
                {
                    data.linkage = Linkage::Internal;
                    data.visibility = Visibility::Default;
                    internalized += 1;
                }
            }
            if data.linkage != Linkage::Internal {
                linkable_items.insert(item);
            }
        }
    }

    let cut_limit = crate::env_get("PLIRON_REPART_CUTCOPY")
        .and_then(|s| s.parse().ok())
        .unwrap_or(80usize);
    let mut closure_copies = 0usize;
    if !add_copy_closure(tcx, &known_data, &mut slots, &mut closure_copies, Some(cut_limit)) {
        return None;
    }

    // Plan-owned cut-edge micro-copies: for tiny inlineable direct callees
    // still split across a slot boundary, materialize a local `Internal` copy
    // in the calling slot so hot loops can inline across the cut. Because the
    // owner root is linkable, `apply_ownership` records the copy in
    // `home_copies` so any surviving copy erases back to a home import.
    let mut cut_copies = 0usize;
    if cut_limit > 0 {
        let mut slot_present: Vec<FxHashSet<MonoItem<'tcx>>> = slots
            .iter()
            .map(|s| s.iter().map(|&(it, _)| it).collect())
            .collect();
        // Collect candidate `(dst_slot, callee_root_id)` pairs deterministically.
        // Only copy cross-slot callees that are genuinely inline-profitable
        // across CGUs: `#[inline(always)]`, `#[inline]` within `cut_limit`,
        // tiny unannotated wrappers (<= 20 MIR stmts), or true leaves
        // (`xcgu::leaf_copyable`). Non-`#[inline]`, non-leaf recursive helpers
        // (e.g. `syn`'s AST sub-parsers) stay out-of-line instead of bloating
        // callers by +165 KB across CGUs.
        let mut leaf_cache: Vec<Option<bool>> = vec![None; num_roots];
        // `PLIRON_REPART_WHY=<symbol substring>` with
        // `PLIRON_TRACE=pliron::stats`: why a callee split from its callers
        // did or did not get a cut-edge copy.
        let why = crate::env_get("PLIRON_REPART_WHY");
        // `PLIRON_REPART_CUTPRIV=<stmts>` (default 0, off): a callee that
        // has exactly one direct call site in a slot — a private helper
        // the CGU cut left split from its only caller — is eligible for a
        // cut-edge copy up to <stmts> MIR stmts, whatever its inline
        // hint. Where the copy lands the inliner sees its `single`
        // free-inline shape (its frame guards still decide the merge);
        // an unused copy erases back to a home import, so a refused
        // merge costs compile time only. `toml_edit`'s `encode_formatted`
        // (84 stmts, one caller, `external` at the calling slot) is the
        // shape this is for.
        let cutpriv: usize = crate::env_get("PLIRON_REPART_CUTPRIV")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        // `PLIRON_REPART_CUTPRIV_LOOP` (default 1): a callee with a MIR
        // loop is out under the rule — merged into its only caller it is
        // a second loop nest in one register-allocation frame, below the
        // inliner's `loopeng` size bound. serde_json's `serialize_str`
        // absorbed `format_escaped_str`'s scan under `=160` and ran
        // +58M instructions; `=0` admits looped callees anyway.
        let cutpriv_loop = !crate::env_is("PLIRON_REPART_CUTPRIV_LOOP", "0");
        let mut priv_loop: Vec<Option<bool>> = vec![None; num_roots];
        // Direct call sites into each root, per slot.
        let mut solo_sites: FxHashMap<(usize, usize), usize> = FxHashMap::default();
        if cutpriv > 0 {
            for (su, s) in slots.iter().enumerate() {
                for &(item, _) in s {
                    if !matches!(item, MonoItem::Fn(_)) {
                        continue;
                    }
                    for callee in get_direct(item, &mut inlined_direct_cache) {
                        if callee != item
                            && let Some(&v) = root_id.get(&callee)
                        {
                            *solo_sites.entry((su, v)).or_default() += 1;
                        }
                    }
                }
            }
        }
        let mut cands: Vec<(usize, usize)> = Vec::new();
        for (su, s) in slots.iter().enumerate() {
            for &(item, _) in s {
                if !matches!(item, MonoItem::Fn(_)) {
                    continue;
                }
                // Large upstream/inlined local copies (for example a loop-bearing
                // worker restored into a moved caller's slot) are only present so
                // their existing out-of-line calls remain representable. Do not use
                // them as discovery roots for further cut-edge copies: completing
                // their dependency chain makes the worker itself inlineable and can
                // turn a cheap libc/helper call into a large inline loop. Roots and
                // compact wrappers still expose their callees.
                if !root_id.contains_key(&item)
                    && known_data.get(&item).is_some_and(|d| d.size_estimate > cut_limit)
                {
                    continue;
                }
                for callee in get_direct(item, &mut inlined_direct_cache) {
                    let Some(&v) = root_id.get(&callee) else {
                        continue;
                    };
                    if root_slot[v] == su || slot_present[su].contains(&callee) {
                        continue;
                    }
                    if roots[v].inline == 3 || roots[v].cold {
                        continue;
                    }
                    let MonoItem::Fn(inst) = roots[v].item else {
                        continue;
                    };
                    let eligible = roots[v].inline == 2
                        || (roots[v].inline == 1 && roots[v].size <= cut_limit)
                        || roots[v].size <= 20
                        || (roots[v].size <= cutpriv
                            && solo_sites.get(&(su, v)).copied().unwrap_or(0) == 1
                            && (!cutpriv_loop
                                || !*priv_loop[v]
                                    .get_or_insert_with(|| mir_loopy_shallow(tcx, inst))))
                        || crate::xcgu::profitable_copy(tcx, inst)
                        || *leaf_cache[v]
                            .get_or_insert_with(|| crate::xcgu::leaf_copyable(tcx, inst, roots[v].size));
                    if why.is_some_and(|w| roots[v].sym.contains(w)) {
                        tracing::info!(target: "pliron::stats",
                            "repart why {}: slot {su} calls it from {}: eligible={eligible} inline={} size={} copyable={} solo={}",
                            roots[v].sym, sym(tcx, item), roots[v].inline, roots[v].size,
                            copyable_required(tcx, inst),
                            solo_sites.get(&(su, v)).copied().unwrap_or(0));
                    }
                    if !eligible {
                        continue;
                    }
                    if !copyable_required(tcx, inst) {
                        continue;
                    }
                    cands.push((su, v));
                }
            }
        }
        cands.sort_by(|&(s1, v1), &(s2, v2)| {
            s1.cmp(&s2).then_with(|| roots[v1].sym.cmp(&roots[v2].sym))
        });
        cands.dedup();
        // `PLIRON_REPART_CUTCLOSURE=<stmts>`: the budget for the bodies a
        // copy drags in (default: three times the cut limit, at least 240).
        let closure_budget = crate::env_get("PLIRON_REPART_CUTCLOSURE")
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| cut_limit.saturating_mul(3).max(240));
        let inl_free = !crate::env_is("PLIRON_REPART_INLFREE", "0");
        for (su, v) in cands {
            let root_item = roots[v].item;
            if slot_present[su].contains(&root_item) {
                continue;
            }
            // Transactional check: verify all non-linkable transitive deps of
            // `root_item` are copyable and stay within `closure_budget`.
            let mut batch: Vec<(MonoItem<'tcx>, MonoItemData)> = Vec::new();
            let mut seen_batch: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
            let mut first = roots[v].data;
            first.inlined = true;
            first.linkage = Linkage::Internal;
            first.visibility = Visibility::Default;
            batch.push((root_item, first));
            seen_batch.insert(root_item);
            let mut total_batch_size = first.size_estimate;
            let mut ok = true;
            let mut bi = 0;
            while bi < batch.len() && ok {
                let cur = batch[bi].0;
                bi += 1;
                if let MonoItem::Fn(inst) = cur
                    && let Some(us) = crate::xcgu::used(tcx, inst)
                {
                    for u in us {
                        let need = u.node;
                        if !crate::xcgu::needs_body(tcx, &need)
                            || !known_data.contains_key(&need)
                            || slot_present[su].contains(&need)
                            || seen_batch.contains(&need)
                        {
                            continue;
                        }
                        if linkable_items.contains(&need) {
                            let profitable_linkable = matches!(need, MonoItem::Fn(dep)
                                if copyable_required(tcx, dep)
                                    && crate::xcgu::profitable_copy(tcx, dep));
                            if !profitable_linkable {
                                continue;
                            }
                        }
                        let MonoItem::Fn(dep) = need else {
                            if why.is_some_and(|w| roots[v].sym.contains(w)) {
                                tracing::info!(target: "pliron::stats",
                                    "repart why {}: slot {su}: no copy, needs non-fn {}", roots[v].sym, sym(tcx, need));
                            }
                            ok = false;
                            break;
                        };
                        if !copyable_required(tcx, dep) {
                            if why.is_some_and(|w| roots[v].sym.contains(w)) {
                                tracing::info!(target: "pliron::stats",
                                    "repart why {}: slot {su}: no copy, dep not copyable {}", roots[v].sym, sym(tcx, need));
                            }
                            ok = false;
                            break;
                        }
                        let mut d = known_data[&need];
                        d.inlined = true;
                        d.linkage = Linkage::Internal;
                        d.visibility = Visibility::Default;
                        // `PLIRON_REPART_INLFREE` (default on, `=0` off): a dep
                        // rustc's own partition marked `inlined` does not spend
                        // the closure budget. Upstream already duplicates those
                        // bodies into every CGU that uses them (and LLVM's
                        // thin-local LTO re-imports them wherever its inliner
                        // asks), so copying one here is parity duplication, not
                        // the unplanned out-of-line root duplication the budget
                        // bounds. winnow's scan chain is the shape: copying
                        // `take_till0/1` (24-40 stmts, under every eligibility
                        // limit) drags in the `offset_for`/`position` closures
                        // of the three nested stream adapters plus range glue —
                        // all upstream-`inlined` — and the batch died on the
                        // budget at the default cut, leaving the byte scan an
                        // out-of-line call in every parser CGU.
                        let charge = if inl_free && was_upstream_inlined.contains_key(&need) {
                            0
                        } else {
                            d.size_estimate
                        };
                        total_batch_size = total_batch_size.saturating_add(charge);
                        if total_batch_size > closure_budget && roots[v].inline != 2 {
                            if why.is_some_and(|w| roots[v].sym.contains(w)) {
                                tracing::info!(target: "pliron::stats",
                                    "repart why {}: slot {su}: no copy, closure {total_batch_size} > {closure_budget} at dep {} (size {}, {} deps so far)",
                                    roots[v].sym, sym(tcx, need), d.size_estimate, batch.len());
                            }
                            ok = false;
                            break;
                        }
                        seen_batch.insert(need);
                        batch.push((need, d));
                    }
                }
            }
            if ok {
                if why.is_some_and(|w| roots[v].sym.contains(w)) {
                    tracing::info!(target: "pliron::stats",
                        "repart why {}: slot {su}: copied with {} deps, closure {total_batch_size}", roots[v].sym, batch.len() - 1);
                }
                for (it, d) in batch {
                    slot_present[su].insert(it);
                    slots[su].push((it, d));
                    cut_copies += 1;
                }
            }
        }
    }

    let mut copies_added = closure_copies + cut_copies;
    if !add_copy_closure(tcx, &known_data, &mut slots, &mut copies_added, None) {
        return None;
    }
    let mut demoted_hidden = 0usize;
    if prune_fref {
        let final_present: Vec<FxHashSet<MonoItem<'tcx>>> = slots
            .iter()
            .map(|s| s.iter().map(|&(it, _)| it).collect())
            .collect();
        let mut real_fref = vec![false; num_roots];
        for (su, s) in slots.iter().enumerate() {
            for &(item, _) in s {
                if !matches!(item, MonoItem::Fn(_)) {
                    continue;
                }
                for dep in get_used(item, &mut inlined_used_cache) {
                    if let Some(&v) = root_id.get(&dep)
                        && root_slot[v] != su
                        && !final_present[su].contains(&dep)
                    {
                        real_fref[v] = true;
                    }
                }
                for callee in get_direct(item, &mut inlined_direct_cache) {
                    if let Some(&v) = root_id.get(&callee)
                        && root_slot[v] != su
                        && !final_present[su].contains(&callee)
                    {
                        real_fref[v] = true;
                    }
                }
            }
        }
        for pi in 0..n {
            for &fn_item in &static_refs[pi] {
                if let Some(&v) = root_id.get(&fn_item)
                    && root_slot[v] != pi
                {
                    real_fref[v] = true;
                }
            }
        }
        let mut foreign_copy_count = vec![0usize; num_roots];
        for (su, s) in slots.iter().enumerate() {
            for &(item, _) in s {
                if let Some(&v) = root_id.get(&item)
                    && root_slot[v] != su
                {
                    foreign_copy_count[v] += 1;
                }
            }
        }
        for s in slots.iter_mut() {
            for &mut (item, ref mut data) in s.iter_mut() {
                if let Some(&u) = root_id.get(&item)
                    && !data.inlined
                    && promoted_hidden[u]
                    && !real_fref[u]
                    && foreign_copy_count[u] <= 1
                    && !exported_syms.contains(&roots[u].sym)
                {
                    data.linkage = Linkage::Internal;
                    data.visibility = Visibility::Default;
                    demoted_hidden += 1;
                }
            }
        }
    }
    let p = finish_plan(tcx, order, slots, moved, movable_len, copies_added);
    if pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats",
            "repart(affinity): {moved}/{movable_len} movable roots reassigned across {n} slots, {internalized} internalized, {demoted_hidden} demoted_hidden, {cut_copies} cut copies, {copies_added} total copies, {} elected homes, {} non-owner copies",
            p.homes.len(), p.home_copies.len());
    }
    Some(p)
}

fn build_plan<'tcx>(tcx: TyCtxt<'tcx>) -> Plan<'tcx> {
    if crate::env_get("PLIRON_REPART") == Some("affinity") {
        return build_affinity_plan(tcx);
    }
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    let n = parts.len();
    let order: Vec<String> = parts
        .iter()
        .map(|p| p.name().as_str().to_string())
        .collect();
    let mut slots: Vec<Vec<(MonoItem<'tcx>, MonoItemData)>> = vec![Vec::new(); n];
    let mut movable: Vec<(MonoItem<'tcx>, MonoItemData, usize)> = Vec::new();
    let mut crate_items: FxHashMap<MonoItem<'tcx>, MonoItemData> = FxHashMap::default();

    for (pi, p) in parts.iter().enumerate() {
        for (&item, &data) in p.items() {
            crate_items.entry(item).or_insert(data);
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
    if !add_copy_closure(tcx, &crate_items, &mut slots, &mut copies_added, None) {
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

pub(crate) fn plan<'tcx>(tcx: TyCtxt<'tcx>) -> &'tcx Plan<'tcx> {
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
