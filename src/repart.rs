//! Backend-owned mono-item slot assignment (`PLIRON_REPART`, spike).
//!
//! rustc still chooses the CGU count and names. This module treats those as
//! object slots, flattens their ordinary function roots into one pool, pins
//! interface/exactly-once items to the upstream slot, and assigns movable
//! roots greedily by the partition's size estimate. It is deliberately a
//! seam prototype: the cost model is rustc's estimate, not pliron's, and
//! incremental compilation keeps the upstream assignment.

use std::cmp::Reverse;

use rustc_attr_ir::Linkage;
use rustc_hash::{FxHashMap, FxHashSet};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as F;
use rustc_middle::mono::{CodegenUnit, MonoItem, MonoItemData, Visibility};
use rustc_middle::ty::{InstanceKind, TyCtxt};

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
) -> (FxHashMap<String, String>, FxHashSet<(String, String)>, FxHashSet<String>) {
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
    let homes: FxHashMap<String, String> = h
        .into_iter()
        .filter(|(_, (_, _, n, any_inlined, always, size))| {
            *any_inlined && (*always || *size >= limit) && *n >= 2
        })
        .filter_map(|(s, (root, inl, _, _, _, _))| root.or(inl).map(|o| (s, o)))
        .collect();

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
                    strong_defs.entry(sym.clone()).or_default().push(name.clone());
                    linkable.insert(sym);
                }
                Linkage::WeakAny | Linkage::WeakODR | Linkage::LinkOnceAny | Linkage::LinkOnceODR => {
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
fn copyable_required<'tcx>(tcx: TyCtxt<'tcx>, inst: rustc_middle::ty::Instance<'tcx>) -> bool {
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
    active(tcx) && plan(tcx).home_copies.contains(&(slot.to_string(), sym.to_string()))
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
    for name in &p.order {
        let Some(items) = p.by_slot.get(name) else { continue };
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
            tracing::info!(target: "pliron::stats",
                "repart item slot={name} sym={sym} mir={} inlined={} linkage={:?} vis={:?} role={role}",
                data.size_estimate, data.inlined, data.linkage, data.visibility);
        }
    }
}
