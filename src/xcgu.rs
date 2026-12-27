//! Cross-CGU local copies (`PLIRON_XCGU`). LLVM gets cross-CGU inlining from
//! thin-local LTO; here a CGU instead gets an internal copy of each small
//! callee that lives in another CGU of this crate, so the inliner can see its
//! body. A copy is made only when everything the body references resolves
//! from this CGU: defined here, used by this CGU's own items (so already
//! visible), or externally linked in its home CGU.

use rustc_attr_ir::Linkage;
use rustc_hash::{FxHashMap, FxHashSet};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as F;
use rustc_middle::mono::{CodegenUnit, CollectionMode, MonoItem};
use rustc_middle::ty::print::with_no_trimmed_paths;
use rustc_middle::ty::{Instance, InstanceKind, TyCtxt};
use rustc_span::Spanned;

// r[impl par.xcgu.eligible]
fn copyable<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, limit: usize) -> bool {
    copyable_as(tcx, inst, limit, None)
}

pub(crate) fn profitable_copy<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
    copyable(tcx, inst, size_limit(tcx))
}

/// [`copyable`], with the symbol the profile knows `inst` by when that
/// is not its symbol in this crate (a dependency's function this crate
/// instantiates for itself, `devirt::Targets::dep_copy`).
fn copyable_as<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, limit: usize, prof_sym: Option<&str>) -> bool {
    // Items and shims (drop glue, closure-once, reify/fnptr, ...) all have
    // MIR bodies LLVM can inline across CGUs; other kinds (virtual,
    // intrinsic, vtable) have no copyable body here.
    if !matches!(inst.def, InstanceKind::Item(_) | InstanceKind::Shim(_)) {
        return false;
    }
    let a = tcx.codegen_instance_attrs(inst.def);
    let bad = F::NAKED
        | F::RUSTC_STD_INTERNAL_SYMBOL
        | F::USED_COMPILER
        | F::USED_LINKER
        | F::COLD
        | F::THREAD_LOCAL
        | F::FOREIGN_ITEM
        | F::EXTERNALLY_IMPLEMENTABLE_ITEM
        | F::ALLOCATOR
        | F::DEALLOCATOR
        | F::REALLOCATOR
        | F::ALLOCATOR_ZEROED;
    // `InlineAttr::Never` fns can't feed the inliner themselves, but a
    // copy still resolves calls made by *other* copies (LLVM's ThinLTO
    // internalizes them the same way); `predefine_fn` marks the copy
    // `no_inline` so the semantics hold — calls stay calls.
    // `#[cold]` fns are copied too, like `InlineAttr::Never` ones: a copy
    // resolves calls made by other copies (`Vec::reserve` calls the cold
    // `do_reserve_and_handle`, internal to its home CGU, so `reserve`
    // itself was uncoverable). The inliner still charges cold callees
    // double. Opt-in: `PLIRON_XCGU_COLD=1`.
    let bad = if crate::env_is("PLIRON_XCGU_COLD", "1") { bad - F::COLD } else { bad };
    if a.flags.intersects(bad)
        || a.symbol_name.is_some()
        || a.linkage.is_some()
        || a.link_section.is_some()
    {
        return false;
    }
    // Non-Rust-ABI fns are FFI entry points and callbacks, handled by
    // address: a copy has its own address, so a pointer taken in this CGU
    // no longer equals the one taken in the home CGU. zlib-rs picks its
    // free path by `self.zfree == Allocator::RUST.zfree`; with
    // `zalloc_rust`/`zfree_rust` copied, alloc and free disagreed and
    // `deflateEnd` freed an over-aligned pointer (uiua's xlsx writer,
    // 2026-10-22). They rarely matter to the inliner anyway.
    if let InstanceKind::Item(def_id) = inst.def
        && matches!(tcx.def_kind(def_id), rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn)
        && !tcx.fn_sig(def_id).skip_binder().abi().is_rustic_abi()
    {
        return false;
    }
    // `PLIRON_XCGU_ALWAYS=1` (opt-in): `#[inline(always)]` bodies are
    // copyable at any size; they inline wherever they land, so a copy
    // costs IR-opt time, not code. memchr's `search_slice_with_raw` kept
    // pulldown's 7-statement `scan_nextline` from reaching its callers.
    // `PLIRON_PGO_XCGU=<size>` (opt-in, with `PLIRON_PGO_USE`): a callee
    // the profile saw entered at least as often as its hot count is
    // copyable up to `<size>`. The default limit keeps copies small
    // because most are speculative; a hot callee is where the calls are,
    // and without its body here `PLIRON_PGO_HOT` has nothing to inline
    // (LLVM's thin-local LTO imports hot callees at 10x its limit).
    let size = tcx.size_estimate(inst);
    if size > limit && limit != usize::MAX {
        static HOT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let hot_size =
            *HOT.get_or_init(|| pliron_cfg::pgo_knob("PLIRON_PGO_XCGU", "4000").and_then(|s| s.parse().ok()).unwrap_or(0));
        if size <= hot_size
            && pliron_ir_opt::pgo::hot_symbol(prof_sym.unwrap_or_else(|| tcx.symbol_name(inst).name))
        {
            return true;
        }
    }
    size <= limit
        || leaf_copyable(tcx, inst, size)
        || (crate::env_is("PLIRON_XCGU_ALWAYS", "1")
            && matches!(
                a.inline,
                rustc_attr_ir::InlineAttr::Always | rustc_attr_ir::InlineAttr::Force { .. }
            ))
}

/// `PLIRON_XCGU_LEAF=<size>` (default 100 via `DEFAULT_VALUES`; `=0` off): a
/// leaf callee, one whose calls go only to `#[cold]` functions, intrinsics
/// or (transitively) other small leaves, is copyable up to `<size>` instead
/// of the plain limit. pulldown-cmark's scanners (`scan_closing_code_fence`,
/// 50k calls from `parse_block` in another CGU) are past the native limit
/// of 50 and stay calls without this; LLVM's thin-local LTO inlines them.
/// Paired with `PLIRON_XCGU_LASTCALL=20` (also default): without it, leaf
/// copies at 100 promote `finish_grow` and rust-protobuf loses +3.2%.
/// Exact callgrind non-nop with REGION (2026-11-18): pulldown -0.40%, json
/// -1.23%, html -0.42%, regex -0.08%, protobuf -0.07%, blind-sig -0.02%,
/// blake3 flat, compression +0.03%.
pub(crate) fn leaf_copyable<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, size: usize) -> bool {
    static LEAF: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let leaf = *LEAF.get_or_init(|| crate::env_get("PLIRON_XCGU_LEAF").and_then(|s| s.parse().ok()).unwrap_or(100));
    if leaf == 0 || size > leaf {
        return false;
    }
    // `PLIRON_XCGU_LEAF_DEPTH` / `_BUDGET` (default 64): how deep and how
    // wide the walk goes. A by-value push reaches the allocator through
    // ten levels of unwind-cleanup drop glue (`push` -> `push_mut` ->
    // drop glue of the item, its fields, `Cow`, `Vec`, `RawVec` ->
    // `RawVec::drop` -> `deallocate`): lol_html's `LimitedVec::push`
    // stayed a call at the old depth 8.
    static DB: std::sync::OnceLock<(u32, usize)> = std::sync::OnceLock::new();
    let (depth, budget0) = *DB.get_or_init(|| {
        (
            crate::env_get("PLIRON_XCGU_LEAF_DEPTH").and_then(|s| s.parse().ok()).unwrap_or(8),
            crate::env_get("PLIRON_XCGU_LEAF_BUDGET").and_then(|s| s.parse().ok()).unwrap_or(64),
        )
    });
    let mut budget = budget0;
    is_leaf(tcx, inst, leaf, depth, &mut budget)
}

/// Every function `inst` calls is `#[cold]`, or itself a leaf of at most
/// `leaf` size (`depth` levels down: the scanners reach their byte loop
/// through `scan_ch_repeat` -> `scan_while` -> `take_while`/`count` and the
/// predicate closure). At most `budget` functions are visited per query.
fn is_leaf<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, leaf: usize, depth: u32, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let Some(items) = used(tcx, inst) else {
        return false;
    };
    items.iter().all(|m| match m.node {
        MonoItem::Fn(c) => {
            let ok = !needs_body(tcx, &m.node)
                || tcx.codegen_instance_attrs(c.def).flags.contains(F::COLD)
                || matches!(c.def, InstanceKind::Item(d) if tcx.intrinsic(d).is_some())
                || (depth > 0
                    && c != inst
                    && matches!(c.def, InstanceKind::Item(_) | InstanceKind::Shim(_))
                    && tcx.size_estimate(c) <= leaf
                    && is_leaf(tcx, c, leaf, depth - 1, budget));
            if !ok
                && pliron_cfg::tracing_on()
                && crate::env_get("PLIRON_STATS_XCGU").is_some_and(|w| with_no_trimmed_paths!(inst.to_string()).contains(&*w))
            {
                tracing::info!(target: "pliron::stats", "xcgu notleaf {} calls {} (size {})",
                    with_no_trimmed_paths!(inst.to_string()), with_no_trimmed_paths!(c.to_string()), tcx.size_estimate(c));
            }
            ok
        }
        _ => true,
    })
}

/// `PLIRON_XCGU_COLDPATH=1` (opt-in): `core::intrinsics::cold_path` needs
/// no body (`rustc_codegen_ssa` lowers it to nothing, a hint).
/// `Vec::push`'s growth branch calls it, and the fallback body is
/// `Internal` per CGU, so a copy of a push made in another CGU was
/// uncoverable. Measured a loss (2026-11-22, exact non-nop): html +0.12%
/// (`Element::get_attribute` takes in ~0.85M and is no longer inlined
/// into its callers), json -0.03%; with `PLIRON_XCGU_LEAF_DEPTH=14` json
/// +1.08% (serde's `next_element_seed`).
fn coldpath_free() -> bool {
    static N: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *N.get_or_init(|| crate::env_is("PLIRON_XCGU_COLDPATH", "1"))
}

pub(crate) fn used<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> Option<&'tcx [Spanned<MonoItem<'tcx>>]> {
    tcx.items_of_instance((inst, CollectionMode::UsedItems))
        .ok()
        .map(|(u, _)| u)
}

/// Deps that need a definition here: `Virtual` calls stay indirect (they
/// dispatch through the vtable), so only `Item`/`Shim` callees count.
///
/// `#[rustc_intrinsic]` fns show up in `used` lists as `Item` instances
/// (via `rustc_intrinsic_const_stable_indirect` fallback bodies), and
/// most of them DO need a body — their callsites take
/// `IntrinsicResult::Fallback` and emit a real call (`integer_min`,
/// `carrying_mul_add`). The exception is the rotate/funnel family, which
/// `codegen_intrinsic_call` lowers to `llvm.fshl`/`llvm.fshr` at every
/// callsite — without the exemption `std::intrinsics::rotate_left` inside
/// SipHash makes `hash_one`'s copy closure uncoverable.
pub(crate) fn needs_body<'tcx>(tcx: TyCtxt<'tcx>, m: &MonoItem<'tcx>) -> bool {
    let MonoItem::Fn(inst) = m else {
        return true;
    };
    match inst.def {
        // Only the *intrinsics* by those names: `core::num::<impl
        // usize>::rotate_left` (an ordinary `#[inline]` method) needs its
        // body like any other callee. Matching the bare name exempted it,
        // and a copied `FxBuildHasher::hash_one` called a `rotate_left`
        // that was internal in its home CGU: undefined symbol at link
        // (nushell `nu-cmd-lang` tests, 2026-10-22).
        InstanceKind::Item(def_id) => !(tcx.intrinsic(def_id).is_some()
            && (coldpath_free() && tcx.opt_item_name(def_id) == Some(rustc_span::sym::cold_path)
            || matches!(
                tcx.opt_item_name(def_id),
                Some(
                    rustc_span::sym::rotate_left
                        | rustc_span::sym::rotate_right
                        | rustc_span::sym::unchecked_funnel_shl
                        | rustc_span::sym::unchecked_funnel_shr
                        | rustc_span::sym::copy
                        | rustc_span::sym::copy_nonoverlapping
                        | rustc_span::sym::write_bytes
                        | rustc_span::sym::compare_bytes
                )
            ))),
        InstanceKind::Shim(_) => true,
        _ => false,
    }
}

/// `PLIRON_XCGU_SIZE` default: wasm gets a bigger one — copies exist to
/// feed the inliner, and wasm's IR-inline `WASM_LIMIT`+`WASM_HOT` reach
/// well past the native hot loop (std `hash_one`'s SipHash, the biggest
/// `bench/wasm` call miss, is ~250 MIR stmts).
fn size_limit<'tcx>(tcx: TyCtxt<'tcx>) -> usize {
    crate::env_get("PLIRON_XCGU_SIZE")
        .and_then(|s| s.parse().ok())
        .unwrap_or(
            if tcx.sess.target.arch == rustc_target::spec::Arch::Wasm32 {
                512
            } else {
                50
            },
        )
}

/// Crate-wide mono-item facts shared by every CGU's copy analysis.
///
/// One rustc process compiles one crate with one `TyCtxt` (the same
/// assumption as `devirt`'s static instance tables), so the interned
/// rustc values are stored with their lifetime erased and only read back
/// under the caller's `'tcx`. Building the table walks the crate's
/// mono-item use closure once; the per-CGU fixpoint then operates on dense
/// `u32` item ids instead of re-hashing `MonoItem`/`InstanceKind` for
/// every membership test in every CGU.
struct MonoTable<'tcx> {
    ids: FxHashMap<MonoItem<'tcx>, u32>,
    items: Vec<MonoItem<'tcx>>,
    /// Item ids of each CGU, in the CGU's own `items()` iteration order.
    cgu_items: Vec<Vec<u32>>,
    /// Item-index-major CGU membership bitmatrix, `stride` words per item.
    stride: usize,
    membership: Vec<u64>,
    inlined: Vec<bool>,
    externs: Vec<bool>,
    needs_body: Vec<bool>,
    size: Vec<usize>,
    used: Vec<Option<Vec<u32>>>,
    copyable_limit: Vec<std::sync::OnceLock<bool>>,
    copyable_max: Vec<std::sync::OnceLock<bool>>,
    limit: usize,
}

impl<'tcx> MonoTable<'tcx> {
    fn id(&self, item: MonoItem<'tcx>) -> u32 {
        *self.ids.get(&item).expect("xcgu mono item outside the use-closure table")
    }

    fn item(&self, id: u32) -> MonoItem<'tcx> {
        self.items[id as usize]
    }

    fn fn_inst(&self, id: u32) -> Option<Instance<'tcx>> {
        match self.item(id) {
            MonoItem::Fn(inst) => Some(inst),
            _ => None,
        }
    }

    fn member(&self, id: u32, cgu: usize) -> bool {
        let bit = id as usize * self.stride + cgu / 64;
        (self.membership[bit] >> (cgu % 64)) & 1 != 0
    }

    fn used(&self, id: u32) -> Option<&[u32]> {
        self.used[id as usize].as_deref()
    }

    fn copyable(&self, tcx: TyCtxt<'tcx>, id: u32, limit: usize) -> bool {
        let Some(inst) = self.fn_inst(id) else { return false };
        if limit == self.limit {
            *self.copyable_limit[id as usize].get_or_init(|| copyable(tcx, inst, limit))
        } else if limit == usize::MAX {
            *self.copyable_max[id as usize].get_or_init(|| copyable(tcx, inst, limit))
        } else {
            copyable(tcx, inst, limit)
        }
    }
}

struct MonoTableBuilder<'tcx> {
    ids: FxHashMap<MonoItem<'tcx>, u32>,
    items: Vec<MonoItem<'tcx>>,
    cgu_items: Vec<Vec<u32>>,
    stride: usize,
    membership: Vec<u64>,
    in_partition: Vec<bool>,
    inlined: Vec<bool>,
    external_link: Vec<bool>,
    used: Vec<Option<Vec<u32>>>,
}

impl<'tcx> MonoTableBuilder<'tcx> {
    fn intern(&mut self, item: MonoItem<'tcx>) -> u32 {
        if let Some(&id) = self.ids.get(&item) {
            return id;
        }
        let id = self.items.len() as u32;
        self.items.push(item);
        self.ids.insert(item, id);
        self.membership.resize(self.membership.len() + self.stride, 0);
        self.in_partition.push(false);
        self.inlined.push(false);
        self.external_link.push(false);
        self.used.push(None);
        id
    }

    fn set_member(&mut self, id: u32, cgu: usize) {
        let bit = id as usize * self.stride + cgu / 64;
        self.membership[bit] |= 1u64 << (cgu % 64);
    }
}

fn build_mono_table<'tcx>(tcx: TyCtxt<'tcx>) -> MonoTable<'tcx> {
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    let stride = parts.len().div_ceil(64);
    let mut b = MonoTableBuilder {
        ids: FxHashMap::default(),
        items: Vec::new(),
        cgu_items: vec![Vec::new(); parts.len()],
        stride,
        membership: Vec::new(),
        in_partition: Vec::new(),
        inlined: Vec::new(),
        external_link: Vec::new(),
        used: Vec::new(),
    };
    for (pi, p) in parts.iter().enumerate() {
        for (&item, data) in p.items() {
            let id = b.intern(item);
            b.set_member(id, pi);
            b.cgu_items[pi].push(id);
            b.in_partition[id as usize] = true;
            b.inlined[id as usize] |= data.inlined;
            b.external_link[id as usize] |= matches!(data.linkage, Linkage::External);
        }
    }
    // Profiled indirect-call targets can include a dependency function
    // instantiated locally; it need not occur in this crate's partition or
    // in any direct-use list. Seed those instances so they are interned
    // before the use-closure walk too.
    crate::devirt::bodies(tcx).for_each_instance(|inst| {
        b.intern(MonoItem::Fn(inst));
    });
    // Intern the transitive mono-item use closure once. `used` itself is a
    // rustc query, but converting its items here keeps the per-CGU analysis
    // from repeating both the query-key traffic and the structural hashing.
    let mut qi = 0;
    while qi < b.items.len() {
        let item = b.items[qi];
        if let MonoItem::Fn(inst) = item
            && let Some(us) = used(tcx, inst)
        {
            let mut ids = Vec::with_capacity(us.len());
            for u in us {
                ids.push(b.intern(u.node));
            }
            b.used[qi] = Some(ids);
        }
        qi += 1;
    }
    let dep = dep_promoted(tcx);
    let n = b.items.len();
    let mut externs = vec![false; n];
    let mut needs = vec![false; n];
    let mut size = vec![0; n];
    for (id, &item) in b.items.iter().enumerate() {
        let promoted = matches!(item, MonoItem::Fn(i) if dep.contains(tcx.symbol_name(i).name));
        externs[id] = b.in_partition[id] && (b.external_link[id] || promoted);
        needs[id] = needs_body(tcx, &item);
        if let MonoItem::Fn(inst) = item {
            size[id] = tcx.size_estimate(inst);
        }
    }
    MonoTable {
        ids: b.ids,
        items: b.items,
        cgu_items: b.cgu_items,
        stride,
        membership: b.membership,
        inlined: b.inlined,
        externs,
        needs_body: needs,
        size,
        used: b.used,
        copyable_limit: (0..n).map(|_| std::sync::OnceLock::new()).collect(),
        copyable_max: (0..n).map(|_| std::sync::OnceLock::new()).collect(),
        limit: size_limit(tcx),
    }
}

fn mono_table<'tcx>(tcx: TyCtxt<'tcx>) -> &'tcx MonoTable<'tcx> {
    static T: std::sync::OnceLock<MonoTable<'static>> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| unsafe {
        std::mem::transmute::<MonoTable<'tcx>, MonoTable<'static>>(build_mono_table(tcx))
    });
    unsafe { std::mem::transmute::<&'static MonoTable<'static>, &'tcx MonoTable<'tcx>>(t) }
}

fn bitset_new(len: usize) -> Vec<u64> {
    vec![0; len.div_ceil(64)]
}

fn bitset_contains(bits: &[u64], id: u32) -> bool {
    (bits[id as usize / 64] >> (id as usize % 64)) & 1 != 0
}

/// Insert `id`; returns whether it was newly inserted.
fn bitset_insert(bits: &mut [u64], id: u32) -> bool {
    let w = id as usize / 64;
    let m = 1u64 << (id as usize % 64);
    let had = bits[w] & m != 0;
    bits[w] |= m;
    !had
}

fn bitset_remove(bits: &mut [u64], id: u32) {
    bits[id as usize / 64] &= !(1u64 << (id as usize % 64));
}

/// `PLIRON_XCGU_PROMOTE` (default `cold`): symbols of Internal fns defined in exactly
/// one CGU (not local copies) that some copyable fn calls but that can't
/// be copied themselves (too big, `#[cold]` chains, ...). Their home CGU
/// defines them hidden-external instead, ThinLTO's promotion of imported
/// functions' locals, so copies elsewhere bind to them: `Vec::reserve`
/// was uncoverable because `do_reserve_and_handle` -> `grow_amortized`
/// were internal to one CGU, and pulldown's `HtmlWriter::run` called it
/// at 30 sites. Computed once per crate.
pub fn promoted<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashSet<String> {
    if crate::repart::active(tcx) {
        return crate::repart::promoted(tcx);
    }
    static P: std::sync::OnceLock<FxHashSet<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut out = dep_promoted(tcx).clone();
        // wasm's copies feed the waffle inliner and link through
        // pliron-wasm-ld (same `is_like_wasm` gate as `home_mode`), so a
        // promoted home def would only grow the module.
        if tcx.sess.target.is_like_wasm {
            return out;
        }
        // `PLIRON_DEVIRT`: guard targets (vtable slot instances) private
        // to one CGU, so guards in other CGUs — of this crate or, by
        // symbol, of another — can name them. Also for a one-CGU crate.
        out.extend(crate::devirt::promotable(tcx).iter().cloned());
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        if parts.len() <= 1 {
            return out;
        }
        if crate::env_get("PLIRON_XCGU_PROMOTE") == Some("copyable") {
            // `=copyable`: also promote single-home Internal items that some
            // CGU actually copies — the only items whose duplicated bodies
            // could bind a linkable home def instead. The copy set itself is
            // the signal: the referencing CGU's demand comes through
            // `copies()`, not the partition used-lists. `is_promoted` inside
            // `copies` reads `dep_promoted` only, so acceptance (and hence
            // inlining reachability) stays identical to the `cold` baseline
            // — an earlier draft promoted every copyable item and grew
            // `kernels` text ~10 KB through extra accepted copies.
            // item -> (linkage, inlined, partitions holding it)
            let mut home: FxHashMap<MonoItem<'tcx>, (Linkage, bool, u32)> = FxHashMap::default();
            for p in parts {
                for (&item, data) in p.items() {
                    let e = home.entry(item).or_insert((data.linkage, data.inlined, 0));
                    e.2 += 1;
                }
            }
            for p in parts {
                for inst in copies(tcx, p) {
                    let item = MonoItem::Fn(inst);
                    if matches!(home.get(&item), Some(&(Linkage::Internal, false, 1))) {
                        out.insert(tcx.symbol_name(inst).name.to_string());
                    }
                }
            }
        }
        if crate::env_get("PLIRON_XCGU_HOME") == Some("mono") {
            // `PLIRON_XCGU_HOME=mono`: promote the elected owner's def of
            // every shared `inlined` mono item so the other partitions'
            // bodies can convert to imports after inlining.
            out.extend(inlined_home(tcx).keys().cloned());
        }
        out
    })
}

/// True if `inst` mentions at least one `DefId` local to the current crate
/// (its own item/shim `DefId`, or any type/const/trait `DefId` inside `inst`).
///
/// By acyclicity of the crate dependency DAG, at most one crate in a static
/// link can contain a local `DefId` in a given `Instance` (and therefore in
/// its mangled symbol name). Promoting an `inlined` CGU-private copy to a
/// strong hidden-external home (`Linkage::Hidden`) is collision-free across
/// `.rlib` archives iff `crate_owns_symbol(tcx, inst)` is true: upstream
/// concrete items with erased lifetime args (e.g. `impl<'w> BundleInserter<'w>
/// { #[inline(always)] fn after_insert(..) }` in `bevy_ecs`) and upstream
/// generics/shims instantiated solely over primitive or upstream types have no
/// local `DefId` here and must stay `Internal`.
pub(crate) fn crate_owns_symbol<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>) -> bool {
    use rustc_middle::ty::{
        ExistentialPredicate, Ty, TyKind, TypeSuperVisitable, TypeVisitable, TypeVisitor,
    };
    use std::ops::ControlFlow;

    if inst.def_id().is_local() {
        return true;
    }
    let _ = tcx;

    struct LocalDefFinder;
    impl<'tcx> TypeVisitor<TyCtxt<'tcx>> for LocalDefFinder {
        type Result = ControlFlow<()>;

        fn visit_ty(&mut self, t: Ty<'tcx>) -> Self::Result {
            match t.kind() {
                TyKind::Adt(def, _) if def.did().is_local() => return ControlFlow::Break(()),
                TyKind::Foreign(did)
                | TyKind::FnDef(did, _)
                | TyKind::Closure(did, _)
                | TyKind::CoroutineClosure(did, _)
                | TyKind::Coroutine(did, _)
                | TyKind::CoroutineWitness(did, _)
                    if did.is_local() =>
                {
                    return ControlFlow::Break(());
                }
                TyKind::Dynamic(preds, _) => {
                    for pred in preds.iter() {
                        match pred.skip_binder() {
                            ExistentialPredicate::Trait(tr) if tr.def_id.is_local() => {
                                return ControlFlow::Break(());
                            }
                            ExistentialPredicate::Projection(proj) if proj.def_id.is_local() => {
                                return ControlFlow::Break(());
                            }
                            ExistentialPredicate::AutoTrait(did) if did.is_local() => {
                                return ControlFlow::Break(());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            t.super_visit_with(self)
        }
    }

    inst.visit_with(&mut LocalDefFinder).is_break()
}

/// `PLIRON_XCGU_HOME=mono`: rustc gives every partition that reaches an
/// `inlined` mono item its own `Internal` copy ("CGU-private copies" —
/// shared generics and drop glue), and each copy emits a `non-external`
/// body the linker can't merge: on `syn` that was 205 functions totalling
/// ~430 KB of rlib text. Maps each such item's symbol to the CGU name
/// elected to emit the single definition — the partition holding the
/// item as a real (`inlined=false`) root when there is one, else the
/// first holder — so `predefine_fn` promotes that def hidden-external
/// (`promoted`) while the other partitions' copies, suppressed in
/// `xcgu_extra`, become `Import`s in `home_copies`.
pub fn inlined_home<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashMap<String, String> {
    if crate::repart::active(tcx) {
        return crate::repart::inlined_home(tcx);
    }
    static M: std::sync::OnceLock<FxHashMap<String, String>> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        // Instances some CGU copies as `extra`: a sole inlined holder's
        // def still needs promoting when foreign copies exist to bind it.
        let mut copied: FxHashSet<String> = FxHashSet::default();
        for p in parts {
            copied.extend(copies(tcx, p).iter().map(|i| tcx.symbol_name(*i).name.to_string()));
        }
        // sym -> (root holder, first inlined holder, holders, any inlined,
        //         always-elect)
        let mut h: FxHashMap<String, (Option<String>, Option<String>, u32, bool, bool)> =
            FxHashMap::default();
        for p in parts {
            for (&item, data) in p.items() {
                let MonoItem::Fn(inst) = item else { continue };
                // Only elect a strong hidden-external home for instances
                // owned by this crate (mentioning at least one local DefId).
                // Upstream concrete items (including those with lifetime args
                // like `BundleInserter<'w>::after_insert`) and upstream
                // generics instantiated solely over upstream/primitive types
                // can produce identical mangled symbols in multiple crates,
                // colliding as duplicate strong symbols at static-link time.
                if !crate_owns_symbol(tcx, inst) {
                    continue;
                }
                let e = h
                    .entry(tcx.symbol_name(inst).name.to_string())
                    .or_default();
                e.2 += 1;
                // Drop glue has a small MIR size estimate but expands
                // into a real body codegen can't inline away — it
                // survives in every holder, so dedup can't lose.
                e.4 |= matches!(
                    inst.def,
                    InstanceKind::Shim(rustc_middle::ty::ShimKind::DropGlue(_, _))
                );
                if data.inlined {
                    e.1.get_or_insert_with(|| p.name().as_str().to_string());
                    e.3 = true;
                } else {
                    e.0 = Some(p.name().as_str().to_string());
                }
            }
        }
        // An item `inlined` in at least one holder gets an owner only when
        // another partition actually duplicates it (a second holder or an
        // `extra` copy): a real-root holder wins, else the first inlined
        // holder. Ordinary small bodies inline away in every CGU and
        // their owner def would emit for nothing (`dead_fns` can't strip
        // `Hidden`), so plain `Item`s need a body over the copy-size bar
        // (`PLIRON_XCGU_MONOMIN`, default 200 MIR stmts — past that the
        // floor stops mattering: every elected owner is a body that
        // plausibly survives inlining); shims and uncopyable bodies
        // always earn it.
        let limit = crate::env_get("PLIRON_XCGU_MONOMIN")
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| 200);
        let mut est: FxHashMap<String, usize> = FxHashMap::default();
        for p in parts {
            for (&item, data) in p.items() {
                let MonoItem::Fn(inst) = item else { continue };
                let e = est
                    .entry(tcx.symbol_name(inst).name.to_string())
                    .or_default();
                *e = (*e).max(data.size_estimate);
            }
        }
        h.into_iter()
            .filter(|(s, (_, _, n, any_inlined, always))| {
                *any_inlined
                    && (*always || est.get(s.as_str()).copied().unwrap_or(0) >= limit)
                    && (*n >= 2 || copied.contains(s.as_str()))
            })
            .filter_map(|(s, (root, inl, _, _, _))| root.or(inl).map(|o| (s, o)))
            .collect()
    })
}

/// The original promotion set — `PLIRON_XCGU_PROMOTE` `cold`/`1`/`0`
/// modes on dependencies of copyable fns. `is_promoted` consults this
/// (not `promoted`) so the `copyable` experiment can't change which
/// copies `copies()` accepts.
fn dep_promoted<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashSet<String> {
    static P: std::sync::OnceLock<FxHashSet<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut out = FxHashSet::default();
        // `=cold` promotes only `#[cold]` deps: enough for `reserve` (its
        // one blocker is the cold `do_reserve_and_handle`) without
        // unlocking every other copy (`=1` reshuffled regex's inlining).
        // Default `cold`; `=1` promotes every uncopyable dep, `=0` none.
        let mode = crate::env_get("PLIRON_XCGU_PROMOTE");
        let cold_only = mode.is_none_or(|m| m == "cold" || m == "copyable");
        if mode == Some("0") {
            return out;
        }
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        if parts.len() <= 1 {
            return out;
        }
        let limit = size_limit(tcx);
        // item -> (linkage, inlined, partitions holding it)
        let mut home: FxHashMap<MonoItem<'tcx>, (Linkage, bool, u32)> = FxHashMap::default();
        for p in parts {
            for (&item, data) in p.items() {
                let e = home.entry(item).or_insert((data.linkage, data.inlined, 0));
                e.2 += 1;
            }
        }
        for p in parts {
            for &item in p.items().keys() {
                let MonoItem::Fn(c) = item else { continue };
                if !copyable(tcx, c, limit) {
                    continue;
                }
                for u in used(tcx, c).unwrap_or(&[]) {
                    let MonoItem::Fn(d) = u.node else { continue };
                    if matches!(home.get(&u.node), Some((Linkage::Internal, false, 1)))
                        && needs_body(tcx, &u.node)
                        && (if cold_only {
                            tcx.codegen_instance_attrs(d.def).flags.contains(F::COLD)
                        } else {
                            !copyable(tcx, d, limit)
                        })
                    {
                        out.insert(tcx.symbol_name(d).name.to_string());
                    }
                }
            }
        }
        // `PLIRON_XCGU_LASTCALL=<size>` (default 20 via `DEFAULT_VALUES`;
        // `=0` off): a dep of more than `<size>` (`size_estimate`) that
        // exactly one function of the crate references stays Internal, and
        // the copies that would need it are not made. Its home inlines it
        // into that one caller for free (the out-of-line body dies);
        // promoted, it is external, the inliner prices it as a `#[cold]`
        // callee and it stays a call. rust-protobuf at `PLIRON_XCGU_SIZE`
        // or `LEAF=100` without this: `grow_amortized` became copyable, so
        // its cold `finish_grow` was promoted, `grow_amortized` shrank to
        // 198 ops and was inlined into `do_reserve_and_handle`, and every
        // one of 132k vector growths went through one more call
        // (`<RawVecInner>::finish_grow`, the `Result` returned through
        // memory): +1.7M..+2.1M instructions in `raw_vec` / prost paths.
        // The keep is released when the dep's sole user is itself
        // copyable: keeping the dep Internal then rejects every copy of
        // the user, so all cross-CGU callers pay `bl user` where an
        // inlined body + `bl dep` is cheaper — OnceCell's
        // `get_or_try_init` (size 14) fast path in every caller vs
        // `bl try_init` on a miss. `grow_amortized` qualifies through
        // `leaf_copyable` (its calls are all `#[cold]`), so
        // `finish_grow` is released and the doubling math inlines into
        // `grow_one` sites again: rust-protobuf +0.6% instr but -2%
        // cycles vs the plain keep (2026-11-24 ab).
        let last: usize = crate::env_get("PLIRON_XCGU_LASTCALL").and_then(|s| s.parse().ok()).unwrap_or(20);
        if last > 0 && !out.is_empty() {
            let mut users: FxHashMap<&str, u32> = FxHashMap::default();
            let mut user_inst: FxHashMap<&str, Instance<'tcx>> = FxHashMap::default();
            for p in parts {
                for &item in p.items().keys() {
                    let MonoItem::Fn(c) = item else { continue };
                    let mut seen_here: FxHashSet<&str> = FxHashSet::default();
                    for u in used(tcx, c).unwrap_or(&[]) {
                        let MonoItem::Fn(d) = u.node else { continue };
                        if d == c {
                            continue;
                        }
                        let s = tcx.symbol_name(d).name;
                        if out.contains(s) && seen_here.insert(s) {
                            *users.entry(s).or_default() += 1;
                            user_inst.entry(s).or_insert(c);
                        }
                    }
                }
            }
            let mut keep: Vec<String> = Vec::new();
            for p in parts {
                for &item in p.items().keys() {
                    let MonoItem::Fn(d) = item else { continue };
                    let s = tcx.symbol_name(d).name;
                    if out.contains(s) && users.get(s).copied().unwrap_or(0) == 1 && tcx.size_estimate(d) > last {
                        if user_inst.get(s).is_some_and(|&c| copyable(tcx, c, limit)) {
                            if pliron_cfg::tracing_on() {
                                tracing::info!(target: "pliron::stats", "xcgu lastcall-rel {} (size {})",
                                    with_no_trimmed_paths!(d.to_string()), tcx.size_estimate(d));
                            }
                            continue;
                        }
                        if pliron_cfg::tracing_on() {
                            tracing::info!(target: "pliron::stats", "xcgu lastcall {} (size {})",
                                with_no_trimmed_paths!(d.to_string()), tcx.size_estimate(d));
                        }
                        keep.push(s.to_string());
                    }
                }
            }
            for s in keep {
                out.remove(&s);
            }
        }
        out
    })
}

/// `PLIRON_XCGU_HOME`: symbols of fns another CGU of this crate can link
/// to: held by exactly one partition, not an `inlined` per-CGU copy, and
/// not `Internal` (or promoted to hidden-external). A copy of one that
/// inlining left called can go back to calling the home definition.
pub fn home_linkable<'tcx>(tcx: TyCtxt<'tcx>) -> &'static FxHashSet<String> {
    if crate::repart::active(tcx) {
        return crate::repart::home_linkable(tcx);
    }
    static H: std::sync::OnceLock<FxHashSet<String>> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        let mut home: FxHashMap<MonoItem<'tcx>, (Linkage, bool, u32)> = FxHashMap::default();
        for p in parts {
            for (&item, data) in p.items() {
                let e = home.entry(item).or_insert((data.linkage, data.inlined, 0));
                e.2 += 1;
            }
        }
        let promoted = promoted(tcx);
        home.into_iter()
            .filter_map(|(item, (linkage, inlined, n))| {
                let MonoItem::Fn(i) = item else { return None };
                let sym = tcx.symbol_name(i).name;
                (n == 1 && !inlined && (linkage != Linkage::Internal || promoted.contains(sym)))
                    .then(|| sym.to_string())
            })
            .collect()
    })
}

/// A copy is *degraded* when it calls a fn of this crate whose body lives
/// in another CGU and is not copied here: the home definition reaches that
/// callee as a local, the copy only through a call. `PLIRON_XCGU_HOME=1`
/// sends only degraded copies home; copies whose callees are all here can
/// beat the home definition (their local linkage feeds spec, sret2reg,
/// deadarg and the internal call ABI: pulldown).
pub fn degraded<'tcx>(
    tcx: TyCtxt<'tcx>,
    inst: Instance<'tcx>,
    cgu: &CodegenUnit<'tcx>,
    copies: &FxHashSet<Instance<'tcx>>,
) -> bool {
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    used(tcx, inst).unwrap_or(&[]).iter().any(|u| {
        let MonoItem::Fn(c) = u.node else { return false };
        c != inst
            && needs_body(tcx, &u.node)
            && !cgu.items().contains_key(&u.node)
            && !copies.contains(&c)
            && parts.iter().any(|p| p.items().contains_key(&u.node))
    })
}

/// Instances from other CGUs to define here as internal copies.
// r[impl par.xcgu.copy]
pub fn copies<'tcx>(tcx: TyCtxt<'tcx>, cgu: &CodegenUnit<'tcx>) -> Vec<Instance<'tcx>> {
    let mut out = if crate::pass_enabled("PLIRON_XCGU_FIXPOINT") {
        copies_fixpoint(tcx, cgu)
    } else {
        copies_legacy(tcx, cgu)
    };
    // Debug: `PLIRON_XCGU_ONLY=@file` keeps only copies whose symbol is
    // listed (delta-debug a copy-caused miscompile with fnbisect's `--names`;
    // dropping a copy another one needs can fail to link);
    // `PLIRON_XCGU_LOG=file` appends every copied symbol to `file.<pid>`.
    if let Some(only) = crate::env_get("PLIRON_XCGU_ONLY")
        && let Some(path) = only.strip_prefix('@')
    {
        let keep: FxHashSet<String> = std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        out.retain(|&i| keep.contains(tcx.symbol_name(i).name));
    }
    if let Some(log) = crate::env_get("PLIRON_XCGU_LOG") {
        // One file per process and one write per CGU: concurrent rustcs
        // appending line by line interleaved names (`cat <log>.*`).
        use std::io::Write;
        let path = format!("{log}.{}", std::process::id());
        let text: String = out
            .iter()
            .map(|&i| format!("{}\n", tcx.symbol_name(i).name))
            .collect();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(text.as_bytes());
        }
    }
    out
}

fn copies_legacy<'tcx>(tcx: TyCtxt<'tcx>, cgu: &CodegenUnit<'tcx>) -> Vec<Instance<'tcx>> {
    let limit = size_limit(tcx);
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    // Single-CGU builds already hold every mono item: no foreign body can
    // be a copy candidate, so skip the used-item scans entirely.
    if parts.len() <= 1 {
        return Vec::new();
    }
    let ours = cgu.items();
    let why = crate::env_get("PLIRON_STATS_XCGU");
    // Copies exist to feed the cross-CGU inliner; more copies than the
    // CGU's own fns would double its IR-opt work for marginal picks.
    // `PLIRON_XCGU_CAP` overrides (absolute count; >=usize::MAX disables).
    // `PLIRON_XCGU_CAP_FLOOR` raises small CGUs when `PLIRON_XCGU_CAP` is
    // not explicitly set. Default on wasm32: 256 (0 disables; native: 0).
    // Measured knee on wasm32 (`size_limit = 512`): zstd -1,511 B &
    // 1.143x -> 1.103x (all 3 helpers inlined), httparse -220 B, csv
    // -1,319 B (128 missed 486 B on zstd and regressed +156 B on csv; 512
    // was byte-identical to 256). Native x86-64 (`size_limit = 50`): 0 B
    // .text delta across 9/10 popular crates and 0..+0.0002% Ir.
    let cap = pliron_cfg::pgo_knob("PLIRON_XCGU_CAP", "100000")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            let base = ours.len();
            let floor = crate::env_get("PLIRON_XCGU_CAP_FLOOR")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(if tcx.sess.target.arch == rustc_target::spec::Arch::Wasm32 {
                    256
                } else {
                    0
                });
            base.max(floor)
        });
    let mut direct: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    let mut cands = Vec::new();
    for item in ours.keys() {
        let MonoItem::Fn(inst) = *item else { continue };
        let us = used(tcx, inst);
        if why.is_some() && us.is_none() && pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "xcgu: used() failed for {}", with_no_trimmed_paths!(inst.to_string()));
        }
        for u in us.unwrap_or(&[]) {
            if let Some(w) = &why
                && let MonoItem::Fn(c) = u.node
                && !ours.contains_key(&u.node)
                && with_no_trimmed_paths!(c.to_string()).contains(*w)
            {
                tracing::info!(target: "pliron::stats",
                    "xcgu cand {} in {}: copyable={} size={}",
                    with_no_trimmed_paths!(c.to_string()),
                    cgu.name(),
                    copyable(tcx, c, limit),
                    tcx.size_estimate(c));
            }
            if direct.insert(u.node)
                && let MonoItem::Fn(c) = u.node
                && !ours.contains_key(&u.node)
                && copyable(tcx, c, limit)
            {
                cands.push(c);
            }
        }
    }
    // Callees of accepted copies are candidates too (up to `PLIRON_XCGU_DEPTH`
    // levels), so a small wrapper's own small callee in a third CGU inlines.
    let depth = crate::env_get("PLIRON_XCGU_DEPTH")
        .and_then(|s| s.parse().ok())
        .unwrap_or(3usize);
    // `seen` seeds with the frontier only: items referenced by our own
    // items are NOT guaranteed-emitted elsewhere (an Internal+inlined
    // mono item can be dead-stripped in its home CGU), so they may still
    // need to become local copies themselves.
    let mut seen: FxHashSet<MonoItem<'tcx>> = cands.iter().map(|&c| MonoItem::Fn(c)).collect();
    let mut accepted: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
    let mut out = Vec::new();
    for _ in 0..depth {
        if cands.is_empty() || out.len() >= cap {
            break;
        }
        let mut refs: FxHashMap<Instance<'tcx>, &[Spanned<MonoItem<'tcx>>]> = FxHashMap::default();
        let mut need: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        for &c in &cands {
            let Some(us) = used(tcx, c) else { continue };
            refs.insert(c, us);
            need.extend(us.iter().map(|u| u.node).filter(|m| !ours.contains_key(m)));
        }
        let mut visible: FxHashSet<MonoItem<'tcx>> = FxHashSet::default();
        if !need.is_empty() {
            for other in parts {
                for m in &need {
                    if let Some(d) = other.items().get(m)
                        && matches!(d.linkage, Linkage::External)
                    {
                        visible.insert(*m);
                    }
                }
            }
        }
        let why = crate::env_get("PLIRON_STATS_XCGU");
        cands.retain(|c| {
            let ok = refs.get(c).is_some_and(|us| {
                us.iter().all(|u| {
                    // A dep on the candidate itself is satisfied by the
                    // copy's own recursive call.
                    u.node == MonoItem::Fn(*c)
                        || ours.contains_key(&u.node)
                        || visible.contains(&u.node)
                        || accepted.contains(&u.node)
                        || !needs_body(tcx, &u.node)
                })
            });
            if !ok
                && let Some(w) = &why
                && with_no_trimmed_paths!(c.to_string()).contains(*w)
            {
                let bad: Vec<String> = refs.get(c).map_or(vec!["<no used items>".into()], |us| {
                    us.iter()
                        .filter(|u| {
                            !(ours.contains_key(&u.node)
                                || visible.contains(&u.node)
                                || accepted.contains(&u.node))
                        })
                        .map(|u| {
                            let home: Vec<String> = parts
                                .iter()
                                .filter_map(|p| {
                                    p.items()
                                        .get(&u.node)
                                        .map(|d| format!("{:?}/inlined={}", d.linkage, d.inlined))
                                })
                                .collect();
                            format!(
                                "{} @ {:?}",
                                with_no_trimmed_paths!(u.node.to_string()),
                                home
                            )
                        })
                        .collect()
                });
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::stats", "xcgu reject {} in {}: {:?}",
                        with_no_trimmed_paths!(c.to_string()),
                        cgu.name(),
                        bad
                    )
                };
            }
            ok
        });
        let mut next = Vec::new();
        // The depth loop's BFS order keeps direct callees first, so a
        // truncate drops only the deepest, least-reachable copies.
        cands.truncate(cap.saturating_sub(out.len()));
        for &c in &cands {
            accepted.insert(MonoItem::Fn(c));
            for u in refs[&c] {
                if seen.insert(u.node)
                    && let MonoItem::Fn(c2) = u.node
                    && !ours.contains_key(&u.node)
                    && copyable(tcx, c2, limit)
                {
                    next.push(c2);
                }
            }
        }
        out.append(&mut cands);
        cands = next;
    }
    out
}

// r[impl par.xcgu.closed]
fn copies_fixpoint<'tcx>(tcx: TyCtxt<'tcx>, cgu: &CodegenUnit<'tcx>) -> Vec<Instance<'tcx>> {
    let limit = size_limit(tcx);
    // Frontier rounds of mono-item use-chains to descend. The emitted set
    // is bounded by `cap` regardless, so a generous bound here just lets
    // deep `#[inline]` helper chains (std's SipHash path is five mono-item
    // levels under `hash_one`) become candidates.
    let depth = crate::env_get("PLIRON_XCGU_DEPTH")
        .and_then(|s| s.parse().ok())
        .unwrap_or(8usize);
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    // Indirect-call promotion (profile-use build): the profiled targets
    // of a function's indirect-call sites are candidates like its direct
    // callees — `devirt::promote` will call them directly behind a
    // guard, and only a body in this CGU lets the inliner take that
    // call. Same size rules (a hot target up to `PLIRON_PGO_XCGU`), and
    // a target that cannot be copied costs its caller nothing: these are
    // not dependencies. `PLIRON_DEVIRT_COPY=0` turns it off.
    let icp = Some(crate::devirt::bodies(tcx))
        .filter(|t| !t.is_empty())
        .filter(|_| !crate::env_is("PLIRON_DEVIRT_COPY", "0"));
    // A one-CGU crate holds all its mono items; only a dependency's
    // function can still be missing.
    if parts.len() <= 1 && icp.is_none_or(|t| t.dep_copy.is_empty()) {
        return Vec::new();
    }
    // Same bound as the legacy path: copies never exceed the CGU's own
    // item count (`PLIRON_XCGU_CAP` overrides; 0 would take none;
    // `PLIRON_XCGU_CAP_FLOOR` raises small CGUs when CAP is unset, default
    // 256 on wasm32 and 0 on native; `=0` disables).
    let cap = pliron_cfg::pgo_knob("PLIRON_XCGU_CAP", "100000")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            let base = cgu.items().len();
            let floor = crate::env_get("PLIRON_XCGU_CAP_FLOOR")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(if tcx.sess.target.arch == rustc_target::spec::Arch::Wasm32 {
                    256
                } else {
                    0
                });
            base.max(floor)
        });
    let why = crate::env_get("PLIRON_STATS_XCGU");
    let x = mono_table(tcx);
    let nitems = x.items.len();
    let cg = parts
        .iter()
        .position(|p| p.name() == cgu.name())
        .expect("codegen unit missing from mono-item partition");
    let in_ours = |id: u32| x.member(id, cg);
    // Size-rejected candidates are otherwise invisible: they never reach
    // `remaining`, so neither `xcgu reject` (fixpoint) nor `xcgu nocopy`
    // (emit) ever names them.
    let size_report = |id: u32| {
        if let Some(w) = &why
            && !x.copyable(tcx, id, limit)
            && let Some(c) = x.fn_inst(id)
            && with_no_trimmed_paths!(c.to_string()).contains(*w)
            && pliron_cfg::tracing_on()
        {
            tracing::info!(target: "pliron::stats", "xcgu toobig {}: {}",
                with_no_trimmed_paths!(c.to_string()),
                x.size[id as usize]
            );
        }
    };
    // `PLIRON_XCGU_INLINED` (default on): `inlined=true` deps ignore the
    // size cap. rustc's partitioning already duplicates an inlined body
    // into every CGU that wants it — the cap is what stops *this* CGU's
    // copy closure from covering them (std's SipHash `d_rounds` is 127 vs
    // the native 50: `hash_one` never covered, so hashmap's probe loop
    // kept `bl hash_one` twice a lookup).
    let inl_size = crate::env_is("PLIRON_XCGU_INLINED", "1");
    let mut direct = bitset_new(nitems);
    let mut frontier: Vec<u32> = Vec::new();
    let mut frontier_set = bitset_new(nitems);
    // Direct-use counts from this CGU's own items: the admission-order
    // priority. A copy's value is the call sites it unlocks *here*; the
    // cap's first-come order otherwise spends the budget on whatever the
    // partitioner happened to list first (std `hash_one` lost hashmap's
    // cgu.1 cap 228+13>224 to singleton copies while having four hot
    // callers in the CGU).
    let mut usecount = vec![0usize; nitems];
    for &oid in &x.cgu_items[cg] {
        let Some(inst) = x.fn_inst(oid) else {
            continue;
        };
        let us = x.used(oid);
        if why.is_some() && us.is_none() && pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "xcgu: used() failed for {}", with_no_trimmed_paths!(inst.to_string()));
        }
        for &u in us.unwrap_or(&[]) {
            usecount[u as usize] += 1;
            if let Some(w) = &why
                && let Some(c) = x.fn_inst(u)
                && !in_ours(u)
                && with_no_trimmed_paths!(c.to_string()).contains(*w)
            {
                tracing::info!(target: "pliron::stats",
                    "xcgu cand {} in {}: copyable={} size={}",
                    with_no_trimmed_paths!(c.to_string()),
                    cgu.name(),
                    x.copyable(tcx, u, limit),
                    x.size[u as usize]);
            }
            if let Some(w) = crate::env_get("PLIRON_STATS_XCGU_CALLER").as_deref()
                && with_no_trimmed_paths!(inst.to_string()).contains(w)
            {
                tracing::info!(target: "pliron::stats",
                    "xcgu dep {} in {} -> {} (ours={})",
                    with_no_trimmed_paths!(inst.to_string()),
                    cgu.name(),
                    with_no_trimmed_paths!(x.item(u).to_string()),
                    in_ours(u));
            }
            if bitset_insert(&mut direct, u)
                && x.fn_inst(u).is_some()
                && !in_ours(u)
            {
                size_report(u);
                if x.copyable(tcx, u, limit)
                    || (inl_size && x.inlined[u as usize] && x.copyable(tcx, u, usize::MAX))
                {
                    frontier.push(u);
                    bitset_insert(&mut frontier_set, u);
                }
            }
        }
    }
    let icp_ok = |name: &str, t: Instance<'tcx>| {
        let id = x.id(MonoItem::Fn(t));
        let ok = copyable_as(tcx, t, limit, Some(name))
            || (inl_size && x.inlined[id as usize] && x.copyable(tcx, id, usize::MAX));
        if let Some(w) = &why
            && with_no_trimmed_paths!(t.to_string()).contains(*w)
            && pliron_cfg::tracing_on()
        {
            tracing::info!(target: "pliron::stats", "xcgu icp cand {} in {}: copyable={ok} size={}",
                with_no_trimmed_paths!(t.to_string()), cgu.name(), x.size[id as usize]);
        }
        ok
    };
    if let Some(targets) = icp {
        for &oid in &x.cgu_items[cg] {
            let Some(inst) = x.fn_inst(oid) else { continue };
            for (name, t) in targets.wanted_by(tcx, inst) {
                let id = x.id(MonoItem::Fn(t));
                if !in_ours(id) && !bitset_contains(&frontier_set, id) && icp_ok(name, t) {
                    frontier.push(id);
                    bitset_insert(&mut frontier_set, id);
                }
            }
        }
    }

    // `seen` seeds with the frontier only: items referenced by our own
    // items are NOT guaranteed-emitted elsewhere (an Internal+inlined
    // mono item can be dead-stripped in its home CGU), so they may still
    // need to become local copies themselves.
    let mut seen = frontier_set.clone();
    // `PLIRON_XCGU_XDEPS=1`: also descend into external deps of copies.
    // A copy emitted in a CGU whose caller binds a local copy instead of
    // the home definition keeps its `visible` deps as out-of-line calls,
    // which leaves them opaque to the inliner and IPO analyses in this
    // CGU; the home CGU's own copy inlines them. Making the external deps
    // copies too closes that gap at the cost of more emit.
    let xdeps = crate::env_is("PLIRON_XCGU_XDEPS", "1");
    let mut candidates: Vec<u32> = Vec::new();
    // `PLIRON_XCGU_GLUEDEPTH` (default on, `=0` off): drop glue does not
    // spend descent depth. Glue calls glue along the type's structure,
    // one mono item per level, and a closure that captures a closure that
    // captures a guard is a chain of them: `Iter::fold`'s copy needs
    // `drop_glue::<{map_fold closure}>` -> `<{for_each closure}>` ->
    // `<{extend_trusted closure}>` -> `<SetLenOnDrop>` ->
    // `SetLenOnDrop::drop`, five levels under the three calls that lead
    // to it, so the copy closure of `[u8]::to_ascii_lowercase`'s
    // `extend_trusted` was cut at the depth limit and `Map::fold` stayed
    // a call in every CGU but its own (lol_html's `as_lowercase_string`).
    // A raised limit admits the chain too, but with it every other deep
    // call chain (`PLIRON_XCGU_DEPTH=16`: pulldown-cmark +0.33M,
    // rust-protobuf +0.26M executed instructions).
    let glue_free = !crate::env_is("PLIRON_XCGU_GLUEDEPTH", "0");
    let is_glue = |i: Instance<'tcx>| {
        matches!(i.def, InstanceKind::Shim(rustc_middle::ty::ShimKind::DropGlue(..)))
    };
    for _ in 0..=depth {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        let mut work = frontier;
        let mut wi = 0;
        while let Some(&c) = work.get(wi) {
            wi += 1;
            let Some(us) = x.used(c) else {
                continue;
            };
            candidates.push(c);
            let cinst = x.fn_inst(c).expect("xcgu candidate is not a function");
            // A copy brings its indirect-call sites along.
            if let Some(targets) = icp {
                for (name, t) in targets.wanted_by(tcx, cinst) {
                    let id = x.id(MonoItem::Fn(t));
                    if !in_ours(id) && !bitset_contains(&seen, id) && icp_ok(name, t) {
                        bitset_insert(&mut seen, id);
                        next.push(id);
                    }
                }
            }
            for &u in us {
                // A non-external dep can't bind to another CGU's symbol at
                // all — it needs a local copy. External deps resolve fine
                // as calls, so a private copy is only worthwhile when
                // their home CGU inlined them (the ThinLTO-import shape).
                if let Some(c2) = x.fn_inst(u)
                    && !in_ours(u)
                    && bitset_insert(&mut seen, u)
                    && (x.inlined[u as usize]
                        || !x.externs[u as usize]
                        || xdeps
                        || tcx.size_estimate(c2) <= 24)
                {
                    size_report(u);
                    if x.copyable(tcx, u, limit)
                        || (inl_size
                            && x.inlined[u as usize]
                            && x.copyable(tcx, u, usize::MAX))
                    {
                        // Glue under glue (or under anything) and what
                        // glue calls stay in this round.
                        if glue_free && (is_glue(c2) || is_glue(cinst)) {
                            work.push(u);
                        } else {
                            next.push(u);
                        }
                    }
                }
            }
        }
        frontier = next;
    }

    let mut remaining = bitset_new(nitems);
    for &c in &candidates {
        bitset_insert(&mut remaining, c);
    }
    loop {
        let removed: Vec<(u32, Vec<u32>)> = candidates
            .iter()
            .copied()
            .filter(|c| bitset_contains(&remaining, *c))
            .filter_map(|c| {
                let bad: Vec<_> = x.used(c)
                    .expect("xcgu candidate without cached used items")
                    .iter()
                    .copied()
                    .filter(|m| {
                        x.needs_body[*m as usize]
                            && !in_ours(*m)
                            && !x.externs[*m as usize]
                            && !bitset_contains(&remaining, *m)
                    })
                    .collect();
                (!bad.is_empty()).then_some((c, bad))
            })
            .collect();
        if removed.is_empty() {
            break;
        }
        for (c, bad) in removed {
            bitset_remove(&mut remaining, c);
            if let Some(w) = &why
                && let Some(cinst) = x.fn_inst(c)
                && with_no_trimmed_paths!(cinst.to_string()).contains(*w)
            {
                let bad: Vec<String> = bad
                    .iter()
                    .map(|&u| {
                        let um = x.item(u);
                        let home: Vec<String> = parts
                            .iter()
                            .filter_map(|p| {
                                p.items()
                                    .get(&um)
                                    .map(|d| format!("{:?}/inlined={}", d.linkage, d.inlined))
                            })
                            .collect();
                        let kind = match um {
                            MonoItem::Fn(inst) => format!("{:?}", inst.def),
                            _ => "?".into(),
                        };
                        format!(
                            "{} [{kind}] @ {:?}",
                            with_no_trimmed_paths!(um.to_string()),
                            home
                        )
                    })
                    .collect();
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::stats", "xcgu reject {} in {}: {:?}",
                        with_no_trimmed_paths!(cinst.to_string()),
                        cgu.name(),
                        bad
                    )
                };
            }
        }
    }

    // Admit in descending direct-use order (stable: the partitioner's
    // order breaks ties). The cap is a fixed budget; spending it on the
    // copies this CGU calls most is strictly better than the arbitrary
    // order, and a displaced copy is by construction one fewer sites
    // wait on.
    // `PLIRON_XCGU_USEORDER=1` (opt-in pending measurement).
    if crate::env_is("PLIRON_XCGU_USEORDER", "1") {
        candidates.sort_by_key(|&c| std::cmp::Reverse(usecount[c as usize]));
    }
    // The emit set must stay ref-closed: a caller emitted without its
    // copy deps leaves dangling refs (stage2: 257 undefined symbols —
    // `take(cap)` kept BFS-front callers while cutting their callee
    // copies). Spend the cap on whole closures instead: admit a
    // candidate only together with its uncovered dep closure, so the
    // closest callees win the budget and anything cut takes its
    // referrers down with it.
    let mut emit = bitset_new(nitems);
    // `inlined=true` items admitted by the `PLIRON_XCGU_INLINED` size
    // exemption don't spend the cap: the partitioner already duplicates
    // them into every CGU that asks, so they aren't the unplanned extra
    // emit the cap bounds. Charging them let one big exempted closure
    // (std `visit_seq`, size 110) evict small copies like postcard's
    // `take_from_bytes` (`cap: 224 + 1 > 224`).
    //
    // `PLIRON_XCGU_TINY` (default 8 MIR stmts, `=0` disables): closures
    // made entirely of <=N-stmt bodies don't spend the cap either. A
    // 3-stmt predicate like `IsNotEmpty::call_mut` costs ~nothing to
    // copy and optimize, but the cap's arbitrary admission order
    // evicted it (`cap: 190 + 2 > 190`), leaving a real call in
    // tokenize's per-token path.
    let tiny_max = crate::env_get("PLIRON_XCGU_TINY")
        .and_then(|s| s.parse().ok())
        .unwrap_or(8usize);
    // `PLIRON_XCGU_SLACK=<n>` (opt-in, `0` off): let whole closures overrun
    // the cap by at most this many items. The cap's order is arbitrary, and
    // blind-sig's hottest CGU filled it exactly before the one-item copy of
    // `mac_digit` that the copied `long` multiply loop needed, leaving that
    // loop with an import where every other CGU had the body.
    let slack = crate::env_get("PLIRON_XCGU_SLACK")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0usize);
    let mut charged = 0usize;
    // Reused closure workspace: `closure_mark[id] == closure_epoch` means
    // the item is in the current closure. This keeps membership O(1)
    // without allocating and zeroing a hash table for every candidate.
    let mut closure_mark = vec![0usize; nitems];
    let mut closure_epoch = 0usize;
    let mut closure_list: Vec<u32> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    // `PLIRON_XCGU_ONLY=<substr>` (EXPERIMENT-ONLY, never default-on):
    // admit only candidates whose name contains the substring — the
    // narrowest possible hand-admission for discriminator measurements
    // (does inlining `hash_one` alone win hashmap / cost hmget?). Deps
    // are unaffected: they ride in the admitted candidate's closure.
    let only = crate::env_get("PLIRON_XCGU_ONLY");
    // `PLIRON_XCGU_NOT=<substr>` (EXPERIMENT-ONLY): the inverse filter —
    // matching items leave `remaining` entirely, so they can neither be
    // admitted nor ride into another candidate's closure as a dep (the
    // closures that need them stay coverable only when the item is
    // external — exactly the no-copy semantics the experiment wants).
    if let Some(o) = crate::env_get("PLIRON_XCGU_NOT") {
        for &c in &candidates {
            if x.fn_inst(c)
                .map(|i| with_no_trimmed_paths!(i.to_string()).contains(o))
                .unwrap_or(false)
            {
                bitset_remove(&mut remaining, c);
            }
        }
    }
    for &c in &candidates {
        if !bitset_contains(&remaining, c) || bitset_contains(&emit, c) {
            continue;
        }
        if let Some(o) = only {
            let nm = x
                .fn_inst(c)
                .map(|i| with_no_trimmed_paths!(i.to_string()))
                .unwrap_or_default();
            if !nm.contains(o) {
                continue;
            }
        }
        closure_epoch += 1;
        let epoch = closure_epoch;
        closure_list.clear();
        stack.clear();
        stack.push(c);
        while let Some(n) = stack.pop() {
            // `externs` only resolves *deps* (the copy calls the external
            // symbol) — it must not skip `c` itself: a candidate that is
            // External in its home CGU is exactly what a local copy is for
            // (std `hash_one` is External in cgu.0 and needed a body here
            // to inline into hashbrown's probe loop).
            if in_ours(n)
                || (n != c && (x.externs[n as usize] || bitset_contains(&emit, n)))
                || !x.needs_body[n as usize]
            {
                continue;
            }
            if !bitset_contains(&remaining, n) || closure_mark[n as usize] == epoch {
                continue;
            }
            closure_mark[n as usize] = epoch;
            closure_list.push(n);
            if x.fn_inst(n).is_some() {
                stack.extend(
                    x.used(n)
                        .expect("xcgu remaining item without cached used items")
                        .iter()
                        .copied(),
                );
            }
        }
        let in_closure = |id: u32| closure_mark[id as usize] == epoch;
        let coverable = closure_list.iter().all(|&n| {
            if x.fn_inst(n).is_none() {
                return false;
            }
            x.used(n).expect("xcgu closure item without cached used items").iter().all(|&u| {
                in_ours(u)
                    || x.externs[u as usize]
                    || bitset_contains(&emit, u)
                    || in_closure(u)
                    || !x.needs_body[u as usize]
            })
        });
        let cost = closure_list
            .iter()
            .filter(|&&n| {
                !(x.fn_inst(n).is_some()
                    && inl_size
                    && x.inlined[n as usize]
                    && !x.copyable(tcx, n, limit))
            })
            .count();
        let tiny = tiny_max > 0
            && closure_list.iter().all(|&n| {
                x.fn_inst(n).is_some() && x.size[n as usize] <= tiny_max
            });
        if coverable && (tiny || charged + cost <= cap.saturating_add(slack)) {
            if let Some(w) = &why
                && let Some(cinst) = x.fn_inst(c)
                && with_no_trimmed_paths!(cinst.to_string()).contains(*w)
                && pliron_cfg::tracing_on()
            {
                let closure: Vec<MonoItem<'tcx>> = closure_list.iter().map(|&id| x.item(id)).collect();
                tracing::info!(target: "pliron::stats", "xcgu emit {} [{:?}] in {} (+{} deps; closure={:?})",
                    with_no_trimmed_paths!(cinst.to_string()),
                    cinst.def,
                    cgu.name(),
                    closure_list.len(),
                    closure,
                );
            }
            // A tiny closure is admitted past the cap because it "costs
            // ~nothing to copy and optimize" — charging it anyway pushed
            // `charged` over the cap by itself, after which no real copy
            // could ever fit again in this CGU (std `hash_one`'s 13-item
            // SipHash closure in hashmap's cgu.1: `cap: 232 + 13 > 224`,
            // the 232 already over 224 on tiny charges alone).
            if !tiny {
                charged += cost;
            }
            for &n in &closure_list {
                bitset_insert(&mut emit, n);
            }
        } else if let Some(w) = &why
            && let Some(cinst) = x.fn_inst(c)
            && with_no_trimmed_paths!(cinst.to_string()).contains(*w)
        {
            let hole: Vec<String> = if coverable {
                vec![format!("cap: {} + {} > {}", charged, cost, cap)]
            } else {
                closure_list
                    .iter()
                    .filter(|&&n| {
                        x.fn_inst(n).is_none()
                            || !x.used(n).expect("xcgu closure item without cached used items").iter().all(|&u| {
                                in_ours(u)
                                    || x.externs[u as usize]
                                    || bitset_contains(&emit, u)
                                    || in_closure(u)
                                    || !x.needs_body[u as usize]
                            })
                    })
                    .map(|&n| with_no_trimmed_paths!(x.item(n).to_string()))
                    .collect()
            };
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::stats", "xcgu nocopy {} in {}: {:?}",
                    with_no_trimmed_paths!(cinst.to_string()),
                    cgu.name(),
                    hole
                )
            };
        }
    }
    let out: Vec<Instance<'tcx>> = candidates
        .into_iter()
        .filter(|c| bitset_contains(&emit, *c))
        .map(|c| x.fn_inst(c).expect("xcgu emitted candidate is not a function"))
        .collect();
    // `PLIRON_XCGU_OUTCOME` (measurement-only): admission role rows —
    // `direct` = directly referenced by this CGU's own items (real demand),
    // `dep` = closure dependency admitted for coverability. Rows are
    // deduped in post-processing (`copies` is also consulted by the
    // promote/home analyses, so a CGU's rows can repeat).
    if let Some(path) = crate::env_get("PLIRON_XCGU_OUTCOME") {
        use std::io::Write;
        let ids: rustc_hash::FxHashMap<Instance<'tcx>, u32> = out
            .iter()
            .map(|&i| (i, x.id(MonoItem::Fn(i))))
            .collect();
        let mut text = String::new();
        for (&i, &id) in ids.iter() {
            let role = if bitset_contains(&direct, id) { "direct" } else { "dep" };
            text.push_str(&format!(
                "ADM\t{}\t{}\t{role}\t{}\n",
                cgu.name(),
                tcx.symbol_name(i).name,
                x.size[id as usize]
            ));
        }
        let p = format!("{path}.{}", std::process::id());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(text.as_bytes());
        }
    }
    out
}
