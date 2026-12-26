//! Survivor-aware per-CGU inline copy dedup (`PLIRON_XDEDUP`, default on;
//! `PLIRON_XDEDUP=0` disables it).
//!
//! Rustc duplicates `#[inline]` bodies (and upstream-primitive shims/generics)
//! as `Linkage::Internal` into every CGU that references them. Static
//! pre-codegen promotion (`repart`/`inlined_home` under `PLIRON_XCGU_MONOMIN`)
//! cannot know which copies survive inlining: lowering the floor emits owners
//! for functions inlined away everywhere, while keeping it at 200 leaves
//! medium-sized crate-owned copies duplicated across CGUs.
//!
//! `PLIRON_XDEDUP=1` elects the owner **after stage A**:
//! - Every candidate stays `Linkage::Local` through stage A (so dead copies
//!   still free cleanly), while its ABI and callsite specialization are frozen
//!   (`spec`, `sret2reg`, `deadarg`, `tailcc`, `scan_avx2_wide`).
//! - At `facts_publish`, each holder publishes whether each candidate survived
//!   stage A as a live body (`xdedup_live`) plus its canonical signature hash
//!   (`xdedup_sigs`), checked equal to the pre-stage-A snapshot.
//! - Stage B of holder `j` waits on all earlier holders `o < j` (via `XNEED`
//!   and `adopt_queries`) and elects `owner(S) = min { o : live(S, o) }`:
//!   - Crate-owned candidates (`xcgu::crate_owns_symbol`): owner exports `S`
//!     with `Linkage::Hidden`; later live holders erase `S` to `Import`.
//!   - Upstream-primitive candidates: owner keeps `S` `Linkage::Local` and
//!     emits a hidden crate-disambiguated alias `__pliron_xd_<crateid>_<S>`;
//!     later live holders erase `S` to `Import` declared under that alias.
//! - At the end of `codegen_crate`, [`verify_crate`] independently recomputes
//!   every election from the published survival bits and checks EVERY holder's
//!   actual emitted object symbol table (post-`MERGEFN`, post-`cgucache`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

use object::{Object, ObjectSymbol, SymbolScope};
use rustc_attr_ir::Linkage;
use rustc_hash::{FxHashMap, FxHashSet};
use rustc_hir::def_id::LOCAL_CRATE;
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as F;
use rustc_middle::mono::{MonoItem, MonoItemData};
use rustc_middle::ty::{Instance, InstanceKind, TyCtxt};
use rustc_session::Session;
use rustc_session::config::OptLevel;

/// Disambiguating prefix for upstream-primitive candidate aliases.
pub(crate) const ALIAS_PREFIX: &str = "__pliron_xd_";

#[derive(Clone, Debug)]
struct Cand {
    /// Strictly ascending participant ordinals of all CGUs holding `sym`.
    holders: Vec<u32>,
    /// `None` if crate-owned; `Some(disambig)` for upstream-primitive items.
    alias: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SymState {
    Absent,
    Undef,
    DefLocal,
    DefHidden,
    DefDynamic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SymPair {
    main: SymState,
    alias: SymState,
}

impl Default for SymState {
    fn default() -> Self {
        SymState::Absent
    }
}

#[derive(Default)]
struct Table {
    active: bool,
    /// Object symbol prefix (`"_"` on Mach-O, `""` on ELF/COFF).
    obj_prefix: &'static str,
    /// Whether the object format is parsed by the `object` crate here.
    verify_obj: bool,
    cands: BTreeMap<String, Cand>,
    by_cgu: FxHashMap<String, Vec<String>>,
    /// Per-ordinal object symbol states captured from the actual emitted `.o`
    /// bytes (both fresh and `cgucache`-replayed CGUs).
    cgu_syms: BTreeMap<u32, BTreeMap<String, SymPair>>,
}

static STATE: LazyLock<Mutex<Table>> = LazyLock::new(Default::default);

pub(crate) fn requested() -> bool {
    pliron_cfg::env_is("PLIRON_XDEDUP", "1")
}

/// True when `PLIRON_XDEDUP` may run for this crate.
///
/// Scoped to ELF and Mach-O: the unconditional object-symbol election verifier
/// parses emitted `.o` bytes with `object`, which here is built with `elf` and
/// `macho` only (no COFF). On Windows/COFF (and any other format) the knob is
/// a safe no-op rather than running dedup without verification.
pub(crate) fn active<'tcx>(tcx: TyCtxt<'tcx>) -> bool {
    requested()
        && tcx.sess.opts.optimize != OptLevel::No
        && !tcx.sess.target.is_like_wasm
        && matches!(
            tcx.sess.target.options.binary_format,
            rustc_target::spec::BinaryFormat::Elf | rustc_target::spec::BinaryFormat::MachO
        )
        && tcx.sess.opts.incremental.is_none()
        && pliron_cfg::pass_enabled("PLIRON_XFACTS")
        && !pliron_cfg::env_is("PLIRON_XFACTS_ALL", "1")
        && !crate::env_set("PLIRON_HOT")
        && !crate::devirt::enabled()
        && tcx.collect_and_partition_mono_items(()).codegen_units.len() > 1
}

/// True when `inst` has clean linkage/ABI attributes for cross-CGU dedup.
fn eligible_instance<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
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
    !a.flags.intersects(bad)
        && a.symbol_name.is_none()
        && a.linkage.is_none()
        && a.link_section.is_none()
}

/// Build the per-crate candidate table from the finalized CGU partition.
/// Called once in `cgupool::begin_inner`, right after ordinals are assigned.
pub(crate) fn begin<'tcx>(tcx: TyCtxt<'tcx>, ord_by_name: &FxHashMap<String, u32>) {
    let mut t = Table::default();
    if !active(tcx) {
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = t;
        return;
    }
    let fmt = tcx.sess.target.options.binary_format;
    t.obj_prefix = if fmt == rustc_target::spec::BinaryFormat::MachO {
        "_"
    } else {
        ""
    };
    t.verify_obj = matches!(
        fmt,
        rustc_target::spec::BinaryFormat::Elf | rustc_target::spec::BinaryFormat::MachO
    );

    let crate_id = tcx.stable_crate_id(LOCAL_CRATE).as_u64();

    struct Acc<'tcx> {
        inst: Instance<'tcx>,
        same_inst: bool,
        all_internal: bool,
        any_inlined: bool,
        eligible: bool,
        holders: Vec<u32>,
    }

    let mut acc: BTreeMap<String, Acc<'tcx>> = BTreeMap::default();
    let mut excluded: FxHashSet<String> = FxHashSet::default();

    let mut visit = |slot_name: &str, items: &[(MonoItem<'tcx>, MonoItemData)]| {
        let Some(&ord) = ord_by_name.get(slot_name) else {
            return;
        };
        for &(item, data) in items {
            let MonoItem::Fn(inst) = item else {
                continue;
            };
            let sym = tcx.symbol_name(inst).name.to_string();
            let e = acc.entry(sym).or_insert_with(|| Acc {
                inst,
                same_inst: true,
                all_internal: true,
                any_inlined: false,
                eligible: eligible_instance(tcx, inst),
                holders: Vec::new(),
            });
            e.same_inst &= e.inst == inst;
            e.all_internal &= data.linkage == Linkage::Internal;
            e.any_inlined |= data.inlined;
            e.holders.push(ord);
        }
    };

    if crate::repart::active(tcx) {
        let p = crate::repart::plan(tcx);
        for slot in p.slot_order() {
            visit(slot, p.slot_items(slot));
        }
        excluded.extend(crate::repart::inlined_home(tcx).keys().cloned());
    } else {
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        excluded.extend(crate::xcgu::promoted(tcx).iter().cloned());
        for p in parts {
            // In legacy mode, skip items that xcgu copies elsewhere (those
            // extra holders are not in the partition's `items()`).
            for inst in crate::xcgu::copies(tcx, p) {
                excluded.insert(tcx.symbol_name(inst).name.to_string());
            }
            let items = p.items_in_deterministic_order(tcx);
            visit(p.name().as_str(), &items);
        }
    }

    let mut ord_to_name: FxHashMap<u32, String> = FxHashMap::default();
    for (name, &ord) in ord_by_name {
        ord_to_name.insert(ord, name.clone());
    }

    for (sym, mut a) in acc {
        if excluded.contains(sym.as_str())
            || !a.same_inst
            || !a.all_internal
            || !a.any_inlined
            || !a.eligible
        {
            continue;
        }
        a.holders.sort_unstable();
        a.holders.dedup();
        if a.holders.len() < 2 {
            continue;
        }
        let alias = if crate::xcgu::crate_owns_symbol(tcx, a.inst) {
            None
        } else {
            Some(format!("{ALIAS_PREFIX}{crate_id:016x}_{sym}"))
        };
        for &ord in &a.holders {
            if let Some(name) = ord_to_name.get(&ord) {
                t.by_cgu.entry(name.clone()).or_default().push(sym.clone());
            }
        }
        t.cands.insert(
            sym,
            Cand {
                holders: a.holders,
                alias,
            },
        );
    }
    for v in t.by_cgu.values_mut() {
        v.sort_unstable();
    }
    t.active = !t.cands.is_empty();
    if pliron_cfg::tracing_on() {
        let aliased = t.cands.values().filter(|c| c.alias.is_some()).count();
        tracing::info!(
            target: "pliron::stats",
            "xdedup init: {} cands ({aliased} aliased) across {} cgus",
            t.cands.len(),
            t.by_cgu.len()
        );
    }
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = t;
}

/// Candidate lookup when building `cgu_name`: returns `Some(alias_opt)` if
/// `sym` participates in `PLIRON_XDEDUP` in this CGU.
pub(crate) fn candidate(cgu_name: &str, sym: &str) -> Option<Option<String>> {
    let t = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !t.active {
        return None;
    }
    let c = t.cands.get(sym)?;
    t.by_cgu.get(cgu_name)?.binary_search_by(|s| s.as_str().cmp(sym)).ok()?;
    Some(c.alias.clone())
}

fn sym_obj_name(prefix: &str, sym: &str) -> String {
    let clean = pliron_clif_lower::obj_sym(sym);
    if prefix.is_empty() {
        clean.to_string()
    } else {
        format!("{prefix}{clean}")
    }
}

fn classify_sym(sym: &object::Symbol<'_, '_>) -> SymState {
    if sym.is_definition() {
        match sym.scope() {
            SymbolScope::Compilation => SymState::DefLocal,
            SymbolScope::Linkage => SymState::DefHidden,
            SymbolScope::Dynamic => SymState::DefDynamic,
            SymbolScope::Unknown => SymState::DefLocal,
        }
    } else if sym.is_undefined() {
        SymState::Undef
    } else {
        SymState::Absent
    }
}

/// Merge a newly seen symbol state for the same object symbol name (if an
/// object ever emits both a local and global symbol, prefer the stronger one).
fn join_state(cur: SymState, next: SymState) -> SymState {
    let rank = |s: SymState| -> u8 {
        match s {
            SymState::Absent => 0,
            SymState::Undef => 1,
            SymState::DefLocal => 2,
            SymState::DefHidden => 3,
            SymState::DefDynamic => 4,
        }
    };
    if rank(next) > rank(cur) { next } else { cur }
}

/// Inspect the actual emitted object bytes of `(cgu_name, ord)` for every
/// `PLIRON_XDEDUP` candidate held by this CGU. Called on BOTH freshly compiled
/// and `cgucache`-replayed CGUs.
pub(crate) fn record_cgu_obj(cgu_name: &str, ord: u32, obj_bytes: &[u8]) {
    let (prefix, verify_obj, wanted): (&'static str, bool, Vec<(String, Option<String>)>) = {
        let t = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !t.active {
            return;
        }
        let Some(syms) = t.by_cgu.get(cgu_name) else {
            return;
        };
        let wanted = syms
            .iter()
            .filter_map(|s| t.cands.get(s).map(|c| (s.clone(), c.alias.clone())))
            .collect();
        (t.obj_prefix, t.verify_obj, wanted)
    };
    if wanted.is_empty() || !verify_obj {
        return;
    }

    let mut pairs: BTreeMap<String, SymPair> = BTreeMap::new();
    let mut lookup: FxHashMap<String, (String, bool)> = FxHashMap::default();
    for (sym, alias_opt) in &wanted {
        pairs.insert(sym.clone(), SymPair::default());
        lookup.insert(sym_obj_name(prefix, sym), (sym.clone(), false));
        if let Some(alias) = alias_opt {
            lookup.insert(sym_obj_name(prefix, alias), (sym.clone(), true));
        }
    }

    let file = object::File::parse(obj_bytes)
        .unwrap_or_else(|e| panic!("xdedup verifier: failed to parse object for {cgu_name}: {e}"));
    for s in file.symbols() {
        let Ok(name) = s.name() else { continue };
        let Some((sym, is_alias)) = lookup.get(name) else {
            continue;
        };
        let st = classify_sym(&s);
        let p = pairs.get_mut(sym).unwrap();
        if *is_alias {
            p.alias = join_state(p.alias, st);
        } else {
            p.main = join_state(p.main, st);
        }
    }

    let mut t = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = t.cgu_syms.insert(ord, pairs) {
        let _ = prev;
        panic!("xdedup verifier: duplicate object record for CGU {cgu_name} (ord {ord})");
    }
}

/// Core verifier logic, separated from global state for direct testing.
fn check_all(
    cands: &BTreeMap<String, Cand>,
    published: &BTreeMap<u32, (FxHashSet<String>, FxHashMap<String, u64>)>,
    cgu_syms: &BTreeMap<u32, BTreeMap<String, SymPair>>,
) -> Result<(usize, usize, usize, usize, usize), Vec<String>> {
    let mut errs = Vec::new();
    let mut n_deduped = 0usize;
    let mut n_aliased = 0usize;
    let mut n_owners = 0usize;
    let mut n_imports = 0usize;
    let mut n_dead = 0usize;

    let mut seen_ords: BTreeSet<u32> = BTreeSet::new();
    for cand in cands.values() {
        seen_ords.extend(cand.holders.iter().copied());
    }
    for ord in &seen_ords {
        if !published.contains_key(ord) {
            errs.push(format!("missing stage-A published facts for ord {ord}"));
        }
        if !cgu_syms.contains_key(ord) {
            errs.push(format!("missing emitted object symbol record for ord {ord}"));
        }
    }
    if !errs.is_empty() {
        return Err(errs);
    }

    for (sym, cand) in cands {
        let is_aliased = cand.alias.is_some();
        if is_aliased {
            n_aliased += 1;
        }
        let expected_owner = cand
            .holders
            .iter()
            .copied()
            .find(|ord| published[ord].0.contains(sym.as_str()));

        // Every surviving holder must agree on the exact frozen signature hash.
        let mut ref_sig: Option<(u32, u64)> = None;
        for &ord in &cand.holders {
            if published[&ord].0.contains(sym.as_str()) {
                match published[&ord].1.get(sym.as_str()) {
                    Some(&sig) => match ref_sig {
                        None => ref_sig = Some((ord, sig)),
                        Some((o0, s0)) if s0 != sig => errs.push(format!(
                            "{sym}: ABI mismatch between ord {o0} ({s0:#x}) and ord {ord} ({sig:#x})"
                        )),
                        _ => {}
                    },
                    None => errs.push(format!(
                        "{sym}: ord {ord} published live without signature hash"
                    )),
                }
            }
        }

        let mut hidden_defs = 0usize;
        let mut undef_refs = 0usize;
        let mut live_count = 0usize;

        for &ord in &cand.holders {
            let live = published[&ord].0.contains(sym.as_str());
            let Some(pair) = cgu_syms[&ord].get(sym.as_str()) else {
                errs.push(format!("{sym}: missing symbol record for holder ord {ord}"));
                continue;
            };
            let export_st = if is_aliased { pair.alias } else { pair.main };
            if !live {
                if matches!(export_st, SymState::DefHidden | SymState::DefDynamic) {
                    errs.push(format!(
                        "{sym}: dead holder ord {ord} wrongly exported symbol ({export_st:?})"
                    ));
                }
                if export_st == SymState::Undef {
                    errs.push(format!(
                        "{sym}: dead holder ord {ord} unexpectedly imported symbol"
                    ));
                }
                continue;
            }
            live_count += 1;
            if Some(ord) == expected_owner {
                n_owners += 1;
                if export_st != SymState::DefHidden {
                    errs.push(format!(
                        "{sym}: elected owner ord {ord} did not emit hidden definition (got {export_st:?})"
                    ));
                } else {
                    hidden_defs += 1;
                }
                if is_aliased && matches!(pair.main, SymState::DefHidden | SymState::DefDynamic) {
                    errs.push(format!(
                        "{sym}: aliased owner ord {ord} exported raw symbol ({:?})",
                        pair.main
                    ));
                }
            } else {
                n_imports += 1;
                if matches!(
                    export_st,
                    SymState::DefLocal | SymState::DefHidden | SymState::DefDynamic
                ) {
                    errs.push(format!(
                        "{sym}: non-owner ord {ord} (expected owner {expected_owner:?}) still defined symbol ({export_st:?})"
                    ));
                }
                if export_st == SymState::Undef {
                    undef_refs += 1;
                }
                if is_aliased && pair.main != SymState::Absent {
                    errs.push(format!(
                        "{sym}: aliased non-owner ord {ord} referenced/defined raw symbol ({:?})",
                        pair.main
                    ));
                }
            }
        }

        if let Some(owner) = expected_owner {
            if hidden_defs != 1 {
                errs.push(format!(
                    "{sym}: expected exactly 1 hidden owner definition (ord {owner}), found {hidden_defs}"
                ));
            }
            if live_count >= 2 {
                n_deduped += 1;
            }
        } else {
            n_dead += 1;
            if hidden_defs != 0 || undef_refs != 0 {
                errs.push(format!(
                    "{sym}: all holders dead, expected 0 exports and 0 imports, got exports={hidden_defs} imports={undef_refs}"
                ));
            }
        }
    }

    if errs.is_empty() {
        Ok((cands.len(), n_deduped, n_aliased, n_owners, n_imports))
    } else {
        let _ = n_dead;
        Err(errs)
    }
}

/// Independent end-of-crate election verifier. Always runs when
/// `PLIRON_XDEDUP` is active (correctness guard, no off switch).
pub(crate) fn verify_crate(_sess: &Session) {
    let (active, verify_obj, cands, cgu_syms) = {
        let t = STATE.lock().unwrap_or_else(|e| e.into_inner());
        (t.active, t.verify_obj, t.cands.clone(), t.cgu_syms.clone())
    };
    if !active || !verify_obj {
        return;
    }
    let published = pliron_ir_opt::state::State::xdedup_published_facts_global();
    match check_all(&cands, &published, &cgu_syms) {
        Ok((n_cands, n_deduped, n_aliased, n_owners, n_imports)) => {
            if pliron_cfg::tracing_on() {
                tracing::info!(
                    target: "pliron::stats",
                    "xdedup verified: cands={n_cands} deduped={n_deduped} aliased={n_aliased} owners={n_owners} imports={n_imports}"
                );
            }
        }
        Err(errs) => {
            let shown = errs.iter().take(16).cloned().collect::<Vec<_>>().join("\n  ");
            panic!(
                "PLIRON_XDEDUP election verifier FAILED ({} error(s)):\n  {shown}",
                errs.len()
            );
        }
    }
}
