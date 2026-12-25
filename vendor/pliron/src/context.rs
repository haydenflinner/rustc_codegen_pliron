// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! [Context] and [Ptr] together provide memory management for `pliron`.

use core::{
    any::Any,
    cell::{Cell, Ref, RefCell, RefMut},
    fmt::Display,
    hash::Hash,
    marker::PhantomData,
};

use crate::{
    arg_error_noloc,
    basic_block::BasicBlock,
    common_traits::Verify,
    dialect::{Dialect, DialectName},
    identifier::Identifier,
    operation::Operation,
    printable::{self, Printable},
    region::Region,
    result::Result,
    std_deps::sync::LazyLock,
    storage_uniquer::UniqueStore,
    r#type::TypeObj,
    uniqued_any::UniquedAny,
    utils::table::{HMap, HSet, IMap},
    verify_err_noloc,
};
use alloc::{boxed::Box, format, string::ToString, vec, vec::Vec};
use slotmap::{SlotMap, new_key_type};

new_key_type! {
    /// The index type for the [SlotMap] used to store IR objects.
    pub struct ArenaIndex;
}

new_key_type! {
    /// The index type for the [SlotMap] used to store auxiliary data.
    pub struct AuxDataIndex;
}

impl Display for ArenaIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl ArenaIndex {
    /// PLIRON: raw key bits (`Key::data().as_ffi()`) in one inlinable
    /// hop — the `new_key_type!`-generated `data()` carries no
    /// `#[inline]`, so `Ptr<T>` methods monomorphized into dependent
    /// crates were paying a real call per decode. Version low bit is
    /// always set (`slotmap` ORs 1 into it), so 0 works as a vacant
    /// tag sentinel for the dense side tables.
    #[inline]
    pub(crate) fn ffi(self) -> u64 {
        self.0.as_ffi()
    }

    #[inline]
    pub(crate) fn from_ffi(raw: u64) -> Self {
        Self(slotmap::KeyData::from_ffi(raw))
    }
}

/// An arena allocation pool for IR objects.
pub type Arena<T> = SlotMap<ArenaIndex, RefCell<T>>;

/// A context stores all IR data of this compilation session.
pub struct Context {
    /// A unique number for each `Value` in the context.
    /// Serves as a generation counter against accessing invalid `Value`s.
    pub(crate) value_counter: Cell<u64>,
    /// PLIRON: Context-wide arena of use slots backing every
    /// [crate::value::DefNode]'s intrusive use list (replaces the
    /// per-def `SmallSet<Use>` hash sets). A use's uid encodes
    /// `(slot_gen << 32) | slot_index` so a stale `Use` can never
    /// alias a recycled slot.
    pub(crate) use_links: RefCell<crate::value::UseLinks>,
    /// Allocation pool for [Operation]s.
    pub(crate) operations: Arena<Operation>,
    /// Allocation pool for [BasicBlock]s.
    pub(crate) basic_blocks: Arena<BasicBlock>,
    /// Allocation pool for [Region]s.
    pub(crate) regions: Arena<Region>,
    /// PLIRON: dense next/prev tables for the intrusive linked lists —
    /// one entry per node, indexed by the `ArenaIndex` index component.
    /// List iteration reads these instead of dereferencing nodes.
    /// See [crate::linked_list::NodeLinks].
    pub(crate) op_links: RefCell<Vec<crate::linked_list::NodeLinks<Operation>>>,
    pub(crate) block_links: RefCell<Vec<crate::linked_list::NodeLinks<BasicBlock>>>,
    /// PLIRON: tagged operations ([Operation::tag]): slot `i` holds the
    /// tagged op's full `ArenaIndex` bits, so a reused slot reads untagged.
    pub(crate) op_tag: RefCell<Vec<u64>>,
    /// PLIRON: per block slot `(version bits, tagged ops linked in it)`
    /// ([BasicBlock::may_hold_tagged]); `u32::MAX` is a sticky "unknown".
    pub(crate) block_tag_count: RefCell<Vec<(u32, u32)>>,
    /// PLIRON: dense dispatch table for [Operation] — `tag` is
    /// `ArenaIndex::ffi()` (0 = vacant), `kind_id` indexes `op_kind_table`
    /// (parallel `Vec<u64>` + `Vec<u16>` = 10 B/slot vs 32 B/slot inline
    /// `(u64, ConcreteOpInfo)`).
    pub(crate) op_kind_tags: Vec<u64>,
    pub(crate) op_kind_ids: Vec<u16>,
    pub(crate) op_kind_table: Vec<crate::op::ConcreteOpInfo>,
    pub(crate) op_kind_map: HMap<core::any::TypeId, u16>,
    /// PLIRON: global pool of region ids owned by [Operation]s — each op
    /// stores an [`crate::operation::OpSpan`] into this Vec instead of an
    /// inline list (DoD step 5). Length changes append a new span and
    /// orphan the old one; CGU-scoped lifetimes keep the garbage bounded.
    pub(crate) op_region_pool: RefCell<Vec<Ptr<Region>>>,
    /// PLIRON: flat pool of op successor operand nodes (DoD step 5).
    pub(crate) op_successor_pool:
        RefCell<Vec<crate::operation::Operand<Ptr<BasicBlock>>>>,
    /// PLIRON: flat pool of op result nodes (DoD step 5).
    pub(crate) op_result_pool: RefCell<Vec<crate::operation::OpResult>>,
    /// PLIRON: flat pool of op operand nodes (DoD step 5).
    pub(crate) op_operand_pool:
        RefCell<Vec<crate::operation::Operand<crate::value::Value>>>,
    /// PLIRON: flat pool of block-argument nodes (DoD step 5).
    pub(crate) block_arg_pool:
        RefCell<Vec<crate::basic_block::BlockArgument>>,
    /// PLIRON: flat pool of operation attribute `(key_id, AttrInstId)` pairs
    /// (8 bytes/entry; each `Operation` stores an `OpSpan`).
    pub(crate) op_attr_pool: RefCell<Vec<(u32, crate::attribute::AttrInstId)>>,
    /// PLIRON: per-`Context` intern table for operation attribute keys.
    pub(crate) attr_keys: RefCell<Vec<Identifier>>,
    pub(crate) attr_key_ids: RefCell<HMap<Identifier, u32>>,
    /// PLIRON: `attr_key_ids` keyed on a static key's text address
    /// ([Identifier::static_key]): the derived `get_attr_*` getters look up
    /// the same `dict_key!` statics on every call.
    pub(crate) attr_key_ptrs: RefCell<HMap<(usize, usize), u32>>,
    /// PLIRON: a direct-mapped cache in front of `attr_key_ptrs`, slot
    /// `(address >> 3 ^ length) % 64`: a getter's lookup is a load and two
    /// compares instead of a borrow and a hash probe. Holds only pairs
    /// `attr_key_ptrs` holds (ids are never reassigned).
    pub(crate) attr_key_cache: [Cell<(usize, usize, u32)>; 64],
    /// Registered [Dialect]s.
    pub(crate) dialects: HMap<DialectName, Dialect>,
    /// Storage for uniqued [TypeObj]s.
    pub(crate) type_store: UniqueStore<TypeObj>,
    /// Storage for other uniqued objects.
    pub(crate) uniqued_any_store: UniqueStore<UniquedAny>,
    /// PLIRON: storage for interned [crate::attribute::AttrObj]s.
    /// `AttributeDict` maps [Identifier] keys to `AttrInstId` indices
    /// into this store instead of owning a `Box<dyn Attribute>` per
    /// entry; the store deduplicates via `hash_attr`/`eq_attr`, so
    /// identical attributes are shared across ops and dict clones are
    /// shallow index copies.
    pub(crate) attr_store: UniqueStore<crate::attribute::AttrEntry>,
    /// Arbitrary data storage. Use [Self::aux_data_map] for dictionary access.
    pub aux_data: SlotMap<AuxDataIndex, Box<dyn Any + Send>>,
    /// A dictionary with keys mapping to an index in [Self::aux_data].
    pub aux_data_map: HMap<Identifier, AuxDataIndex>,
    /// PLIRON: memo for IR-level type layout queries. [TypeHandle] indices
    /// are Context-scoped and types are immutable once interned (a
    /// `deref_mut` mutation may not change hash/layout-relevant contents),
    /// so the result is exact for the Context's lifetime.
    pub ty_size_align: RefCell<HMap<crate::r#type::TypeHandle, (u64, u64)>>,
    /// PLIRON: debug-info notes on values (`-g` when optimizing): opaque
    /// ids the owner attaches to a [crate::value::Value]. They are not
    /// uses — no pass sees them — but [crate::value::Value::replace_all_uses_with]
    /// moves a value's notes onto its replacement, so a note follows the
    /// value through rewrites (LLVM's `ValueAsMetadata` RAUW). Uids are
    /// never reused, so notes left on erased values are inert.
    pub dbg_notes: RefCell<rustc_hash::FxHashMap<crate::value::Value, smallvec::SmallVec<[u32; 2]>>>,
}

/// PLIRON: owners ordered by `off`, as `sort_unstable_by_key` would
/// leave them: a stable two-pass LSD radix sort (16-bit digits)
/// once there are enough of them. Offsets of a well-formed pool are
/// unique, so the order is the sorted one; two equal offsets mean
/// overlapping spans, which the caller detects in any order of the
/// equal pair and then leaves the pool alone. The comparison sort
/// was about 10G instructions of polars_core's compile.
#[doc(hidden)]
pub fn sort_owners_by_off<P: Copy>(owners: &mut Vec<(u32, u32, P)>) {
    const RADIX_MIN: usize = 4096;
    if owners.len() < RADIX_MIN {
        owners.sort_unstable_by_key(|&(off, _, _)| off);
        return;
    }
    let mut tmp: Vec<(u32, u32, P)> = Vec::with_capacity(owners.len());
    let mut count = alloc::vec![0u32; 1 << 16];
    for shift in [0u32, 16] {
        let src: &[(u32, u32, P)] = owners;
        count.iter_mut().for_each(|c| *c = 0);
        for &(off, _, _) in src {
            count[((off >> shift) & 0xffff) as usize] += 1;
        }
        if shift == 16 && count[0] as usize == src.len() {
            // Every offset below 2^16: the first pass already sorted.
            break;
        }
        let mut sum = 0u32;
        for c in count.iter_mut() {
            let n = *c;
            *c = sum;
            sum += n;
        }
        tmp.clear();
        tmp.extend_from_slice(src);
        for &e in src {
            let d = ((e.0 >> shift) & 0xffff) as usize;
            tmp[count[d] as usize] = e;
            count[d] += 1;
        }
        core::mem::swap(owners, &mut tmp);
    }
}

impl Context {
    /// PLIRON: (live operations, live blocks, values ever allocated) —
    /// for memory accounting (`PLIRON_MEM_MARK`).
    pub fn ir_stats(&self) -> (usize, usize, u64) {
        (self.operations.len(), self.basic_blocks.len(), self.value_counter.get())
    }

    /// PLIRON: bytes reserved by each big container (capacity x element
    /// size), and live element counts for the pools — `PLIRON_MEM_MARK`.
    /// PLIRON: same accounting as [`Self::mem_report`], as one number —
    /// reserved bytes across the big containers. Used by the cgupool's
    /// `PLIRON_CGU_MEMCAP` growth estimate.
    pub fn approx_bytes(&self) -> u64 {
        use core::mem::size_of;
        fn v<T>(x: &Vec<T>) -> u64 {
            (x.capacity() * size_of::<T>()) as u64
        }
        (self.operations.capacity() * (size_of::<core::cell::RefCell<Operation>>() + 8)
            + self.basic_blocks.capacity()
                * (size_of::<core::cell::RefCell<BasicBlock>>() + 8)) as u64
            + v(&self.use_links.borrow().arena)
            + v(&self.op_links.borrow())
            + v(&self.block_links.borrow())
            + v(&self.op_kind_tags)
            + v(&self.op_kind_ids)
            + v(&self.op_operand_pool.borrow())
            + v(&self.op_result_pool.borrow())
            + v(&self.op_successor_pool.borrow())
            + v(&self.block_arg_pool.borrow())
            + v(&self.op_region_pool.borrow())
            + v(&self.op_attr_pool.borrow())
    }

    /// PLIRON: bytes *in use* (length x element size, not capacity) per big
    /// container, with the live op count, for `PLIRON_MEM_MARK`'s `ctxlen`
    /// mark: what one op costs, container by container.
    pub fn mem_len_report(&self) -> alloc::string::String {
        use core::mem::size_of;
        fn vb<T>(x: &Vec<T>) -> (usize, usize) {
            (x.len() * size_of::<T>(), size_of::<T>())
        }
        let nops = self.operations.len();
        // Slot = the value plus slotmap's u32 version.
        let slot_op = size_of::<RefCell<Operation>>() + 8;
        let slot_bb = size_of::<RefCell<BasicBlock>>() + 8;
        let parts: [(&str, (usize, usize)); 11] = [
            ("ops", (nops * slot_op, slot_op)),
            ("blocks", (self.basic_blocks.len() * slot_bb, slot_bb)),
            ("use_links", vb(&self.use_links.borrow().arena)),
            ("op_links", vb(&self.op_links.borrow())),
            ("block_links", vb(&self.block_links.borrow())),
            ("op_kind", (self.op_kind_tags.len() * 10, 10)),
            ("operands", vb(&self.op_operand_pool.borrow())),
            ("results", vb(&self.op_result_pool.borrow())),
            ("succs", vb(&self.op_successor_pool.borrow())),
            ("bargs", vb(&self.block_arg_pool.borrow())),
            ("attrs", vb(&self.op_attr_pool.borrow())),
        ];
        let tot: usize = parts.iter().map(|p| p.1.0).sum();
        let mut out = alloc::format!("nops={nops} total={}KB perop={}B", tot >> 10, tot / nops.max(1));
        for (n, (b, sz)) in parts.iter() {
            out += &alloc::format!(" {n}={}B@{sz}", b / nops.max(1));
        }
        out
    }

    pub fn mem_report(&self) -> alloc::string::String {
        use core::mem::size_of;
        fn v<T>(name: &str, x: &Vec<T>) -> alloc::string::String {
            format!("{name}={}MB/{}", (x.capacity() * size_of::<T>()) >> 20, x.len())
        }
        let ops = self.operations.capacity() * (size_of::<core::cell::RefCell<Operation>>() + 8);
        let blks = self.basic_blocks.capacity() * (size_of::<core::cell::RefCell<BasicBlock>>() + 8);
        [
            format!("ops={}MB/{}", ops >> 20, self.operations.len()),
            format!("blocks={}MB/{}", blks >> 20, self.basic_blocks.len()),
            v("use_links", &self.use_links.borrow().arena),
            v("op_links", &self.op_links.borrow()),
            v("block_links", &self.block_links.borrow()),
            format!(
                "op_kind={}MB/{}",
                (self.op_kind_tags.capacity() * size_of::<u64>()
                    + self.op_kind_ids.capacity() * size_of::<u16>())
                    >> 20,
                self.op_kind_tags.len()
            ),
            v("operands", &self.op_operand_pool.borrow()),
            v("results", &self.op_result_pool.borrow()),
            v("succs", &self.op_successor_pool.borrow()),
            v("bargs", &self.block_arg_pool.borrow()),
            v("regions", &self.op_region_pool.borrow()),
            v("attrs", &self.op_attr_pool.borrow()),
        ]
        .join(" ")
    }

    /// PLIRON: drop orphaned entries from the flat span pools, preserving
    /// every live span's contents and order and rewriting only pool offsets.
    /// `Value` identity is `(defining entity, uid)`, not pool position, and
    /// operand/successor use identity is the independent `use_uid`. Returns
    /// dropped entries as `[results, operands, successors, block_args, regions]`.
    /// Pass-boundary use only: no pool slice may be borrowed while this runs.
    // r[impl iropt.ircompact]
    pub fn compact_ir_pools(&mut self) -> [usize; 5] {
        use crate::operation::OpSpan;

        fn compact_cap(total: usize) -> usize {
            if total == 0 {
                0
            } else {
                // Keep ~1.5% headroom so a handful of `iropt_tail` pushes do
                // not immediately double every compacted pool (syn/ra cgu-1:
                // +26.5/+29.0 MiB capacity jump at `pre-lower`).
                total + (total / 64).max(64)
            }
        }

        // Single scan over `operations` collecting only non-empty spans;
        // empty spans own no entries so they are immediately reset to off=0.
        let mut res_owners: Vec<(u32, u32, Ptr<Operation>)> = Vec::new();
        let mut opd_owners: Vec<(u32, u32, Ptr<Operation>)> = Vec::new();
        let mut suc_owners: Vec<(u32, u32, Ptr<Operation>)> = Vec::new();
        let mut reg_owners: Vec<(u32, u32, Ptr<Operation>)> = Vec::new();
        let mut att_owners: Vec<(u32, u32, Ptr<Operation>)> = Vec::new();
        for (idx, cell) in self.operations.iter() {
            let mut op = cell.borrow_mut();
            let ptr = Ptr::<Operation> {
                idx,
                _dummy: PhantomData,
            };
            macro_rules! push_or_zero {
                ($owners:ident, $field:ident) => {
                    let span = op.$field;
                    if span.len == 0 {
                        op.$field.off = 0;
                    } else {
                        $owners.push((span.off, span.len, ptr));
                    }
                };
            }
            push_or_zero!(res_owners, results);
            push_or_zero!(opd_owners, operands);
            push_or_zero!(suc_owners, successors);
            push_or_zero!(reg_owners, regions);
            push_or_zero!(att_owners, attrs);
        }

        macro_rules! compact_pool {
            ($pool:ident, $owners:ident, $field:ident) => {{
                let mut owners = $owners;
                sort_owners_by_off(&mut owners);
                let mut end = 0u32;
                let mut overlapped = false;
                let mut in_order = true;
                for &(off, len, _) in &owners {
                    if off < end {
                        overlapped = true;
                        break;
                    }
                    if off != end {
                        in_order = false;
                    }
                    end = off.saturating_add(len);
                }
                let before = self.$pool.borrow().len();
                if overlapped || (in_order && end as usize == before) {
                    0
                } else {
                    let old = core::mem::take(self.$pool.get_mut());
                    let total: usize = owners.iter().map(|&(_, len, _)| len as usize).sum();
                    let mut new = Vec::with_capacity(compact_cap(total));
                    let mut it = old.into_iter();
                    let mut pos = 0u32;
                    for (off, len, ptr) in owners {
                        if off > pos {
                            for _ in pos..off {
                                let _ = it.next();
                            }
                            pos = off;
                        }
                        let new_off = new.len() as u32;
                        for _ in 0..len {
                            new.push(it.next().unwrap_or_else(|| {
                                panic!(
                                    "IR pool span outside its pool: off={off} len={len} pos={pos} live={} before={before}",
                                    new.len()
                                )
                            }));
                            pos += 1;
                        }
                        ptr.deref_mut(self).$field = OpSpan { off: new_off, len };
                    }
                    let dropped = before - new.len();
                    *self.$pool.get_mut() = new;
                    dropped
                }
            }};
        }

        let results = compact_pool!(op_result_pool, res_owners, results);
        let operands = compact_pool!(op_operand_pool, opd_owners, operands);
        let successors = compact_pool!(op_successor_pool, suc_owners, successors);
        let regions = compact_pool!(op_region_pool, reg_owners, regions);
        let _attrs = compact_pool!(op_attr_pool, att_owners, attrs);

        let mut blk_owners: Vec<(u32, u32, Ptr<BasicBlock>)> = Vec::new();
        for (idx, cell) in self.basic_blocks.iter() {
            let mut blk = cell.borrow_mut();
            let span = blk.args;
            if span.len == 0 {
                blk.args.off = 0;
            } else {
                blk_owners.push((
                    span.off,
                    span.len,
                    Ptr::<BasicBlock> {
                        idx,
                        _dummy: PhantomData,
                    },
                ));
            }
        }
        let block_args = compact_pool!(block_arg_pool, blk_owners, args);

        [results, operands, successors, block_args, regions]
    }

    #[doc(hidden)]
    pub fn op_operand_pool_len_cap_for_test(&self) -> (usize, usize) {
        let p = self.op_operand_pool.borrow();
        (p.len(), p.capacity())
    }

    pub fn new() -> Context {
        Self::default()
    }

    /// PLIRON: pre-reserve the big containers for a CGU of about `ops`
    /// operations. Growth of the `Vec`-backed arenas and pools copies
    /// their full contents on every doubling (the `_platform_memmove`
    /// hotspot in construction profiles); reserving once up front turns
    /// that into a single large, lazily-committed allocation — untouched
    /// excess capacity never becomes RSS. Estimates may overshoot freely
    /// (virtual memory only); undershooting just falls back to the usual
    /// doubling past the reservation.
    pub fn reserve_ir(&mut self, ops: usize) {
        self.operations.reserve(ops);
        self.basic_blocks.reserve(ops / 6 + 256);
        self.regions.reserve(256);
        self.op_links.borrow_mut().reserve(ops);
        self.block_links.borrow_mut().reserve(ops / 6 + 256);
        self.op_kind_tags.reserve(ops);
        self.op_kind_ids.reserve(ops);
        self.op_operand_pool.borrow_mut().reserve(ops * 2 + 1024);
        self.op_result_pool.borrow_mut().reserve(ops + 1024);
        self.op_successor_pool.borrow_mut().reserve(ops / 2 + 256);
        self.block_arg_pool.borrow_mut().reserve(ops / 2 + 256);
        self.op_region_pool.borrow_mut().reserve(1024);
        self.op_attr_pool.borrow_mut().reserve(ops + 1024);
        // Uses run a little ahead of operands (successors add more).
        self.use_links.borrow_mut().arena.reserve(ops * 2 + 2048);
    }

    /// Is the IR in this context empty?
    /// An IR is considered empty if it has no operations, basic blocks, or regions.
    /// This does not check for types, dialects, ops, or aux_data stored in the context.
    pub fn is_ir_empty(&self) -> bool {
        self.operations.is_empty() && self.basic_blocks.is_empty() && self.regions.is_empty()
    }

    /// Get a unique number for a new value.
    pub(crate) fn get_new_value_uid(&self) -> u64 {
        let uid = self.value_counter.get();
        self.value_counter.set(uid + 1);
        uid
    }

    /// PLIRON: intern a `ConcreteOpInfo` to a compact `u16` index.
    pub(crate) fn intern_op_kind(&mut self, kind: crate::op::ConcreteOpInfo) -> u16 {
        if let Some(&id) = self.op_kind_map.get(&kind.1) {
            return id;
        }
        let id = u16::try_from(self.op_kind_table.len()).expect("more than 65535 distinct op types");
        self.op_kind_table.push(kind);
        self.op_kind_map.insert(kind.1, id);
        id
    }

    /// PLIRON: intern an operation attribute key to a per-`Context` `u32`.
    pub(crate) fn intern_attr_key(&self, k: &Identifier) -> u32 {
        if let Some(id) = self.attr_key_id(k) {
            return id;
        }
        let mut keys = self.attr_keys.borrow_mut();
        let id = keys.len() as u32;
        keys.push(k.clone());
        self.attr_key_ids.borrow_mut().insert(k.clone(), id);
        id
    }

    /// PLIRON: look up an already-interned attribute key id without allocating.
    #[inline]
    pub(crate) fn attr_key_id(&self, k: &Identifier) -> Option<u32> {
        let Some(sk) = k.static_key() else {
            return self.attr_key_ids.borrow().get(k).copied();
        };
        let slot = &self.attr_key_cache[((sk.0 >> 3) ^ sk.1) & 63];
        let (ca, cl, cid) = slot.get();
        if ca == sk.0 && cl == sk.1 {
            return Some(cid);
        }
        if let Some(&id) = self.attr_key_ptrs.borrow().get(&sk) {
            slot.set((sk.0, sk.1, id));
            return Some(id);
        }
        let id = self.attr_key_ids.borrow().get(k).copied()?;
        self.attr_key_ptrs.borrow_mut().insert(sk, id);
        slot.set((sk.0, sk.1, id));
        Some(id)
    }

    // PLIRON: `get_new_use_uid`/`use_counter` removed — use uids now
    // come from the `use_links` slot index + generation
    // (see [crate::value::UseLinks]).
}

impl Default for Context {
    fn default() -> Self {
        let mut ctx = Context {
            value_counter: Cell::new(0),
            use_links: RefCell::new(crate::value::UseLinks::new()),
            operations: Arena::default(),
            basic_blocks: Arena::default(),
            regions: Arena::default(),
            op_links: RefCell::new(Vec::new()),
            block_links: RefCell::new(Vec::new()),
            op_tag: RefCell::new(Vec::new()),
            block_tag_count: RefCell::new(Vec::new()),
            op_kind_tags: Vec::new(),
            op_kind_ids: Vec::new(),
            op_kind_table: Vec::new(),
            op_kind_map: HMap::default(),
            op_region_pool: RefCell::new(Vec::new()),
            op_successor_pool: RefCell::new(Vec::new()),
            op_result_pool: RefCell::new(Vec::new()),
            op_operand_pool: RefCell::new(Vec::new()),
            block_arg_pool: RefCell::new(Vec::new()),
            op_attr_pool: RefCell::new(Vec::new()),
            attr_keys: RefCell::new(Vec::new()),
            attr_key_ids: RefCell::new(HMap::default()),
            attr_key_ptrs: RefCell::new(HMap::default()),
            attr_key_cache: std::array::from_fn(|_| Cell::new((0, 0, 0))),
            dialects: HMap::default(),
            type_store: UniqueStore::default(),
            uniqued_any_store: UniqueStore::default(),
            attr_store: UniqueStore::default(),
            aux_data: SlotMap::with_key(),
            aux_data_map: HMap::default(),
            ty_size_align: RefCell::new(HMap::default()),
            dbg_notes: RefCell::new(Default::default()),
        };

        // Verify that all dictionary keys are unique.
        if let Err(err) = &*DICT_KEYS_VERIFIER {
            panic!("{}", err.err);
        }

        // Run all context registrations
        for registration in get_context_registrations() {
            registration(&mut ctx);
        }

        ctx
    }
}

// Static assertion to ensure that [Context] is [Send].
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<Context>();
};

pub(crate) mod private {
    use super::*;

    /// An IR object owned by Context
    pub trait ArenaObj
    where
        Self: Sized,
    {
        /// Get the arena that has allocated this object.
        fn get_arena(ctx: &Context) -> &Arena<Self>;
        /// Get the arena that has allocated this object.
        fn get_arena_mut(ctx: &mut Context) -> &mut Arena<Self>;
        /// Get a Ptr to self.
        fn get_self_ptr(&self, ctx: &Context) -> Ptr<Self>;
        /// If this object contains any ArenaObj itself, it must dealloc()
        /// all of those sub-objects. This is called when self is deallocated.
        fn dealloc_sub_objects(ptr: Ptr<Self>, ctx: &mut Context);

        /// Allocates object on the arena, given a creator function.
        fn alloc<T: FnOnce(Ptr<Self>) -> Self>(ctx: &mut Context, f: T) -> Ptr<Self> {
            let creator = |idx: ArenaIndex| {
                let t = f(Ptr::<Self> {
                    idx,
                    _dummy: PhantomData::<Self>,
                });
                RefCell::new(t)
            };
            Ptr::<Self> {
                idx: Self::get_arena_mut(ctx).insert_with_key(creator),
                _dummy: PhantomData,
            }
        }

        /// Deallocates this object from the arena.
        fn dealloc(ptr: Ptr<Self>, ctx: &mut Context) {
            Self::dealloc_sub_objects(ptr, ctx);
            Self::get_arena_mut(ctx).remove(ptr.idx);
        }
    }
}

use private::ArenaObj;

/// Pointer to an IR Object owned by Context.
pub struct Ptr<T: ArenaObj> {
    pub(crate) idx: ArenaIndex,
    pub(crate) _dummy: PhantomData<T>,
}

impl<T: ArenaObj> core::fmt::Debug for Ptr<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Ptr<{}>[{}]", core::any::type_name::<T>(), self.idx)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Attempt to dereference a dangling Ptr")]
pub struct DanglingPtrDerefError;

impl<T: ArenaObj> Ptr<T> {
    /// PLIRON: whether the object this points to still exists (same slot
    /// and version) — false after it was erased, even if the slot was reused.
    pub fn is_live(&self, ctx: &Context) -> bool {
        T::get_arena(ctx).contains_key(self.idx)
    }
}

impl<'a, T: ArenaObj> Ptr<T> {
    /// Borrow the inner [RefCell] and return a [Ref] to the pointee.
    /// The borrow is live as long as the returned [Ref] lives.
    /// Panics on dangling [Ptr] or borrow interior mutability errors.
    /// Run `cargo` with options `+nightly -Zbuild-std -Zbuild-std-features="debug_refcell"`
    /// to enable printing the interior mutability violation locations.
    #[track_caller]
    pub fn deref(&self, ctx: &'a Context) -> Ref<'a, T> {
        T::get_arena(ctx)
            .get(self.idx)
            .expect("Dangling Ptr deref")
            .borrow()
    }

    /// Mutably borrow the inner [RefCell] and return a [RefMut] to the pointee.
    /// The borrow is live as long as the returned [RefMut] lives.
    /// Panics on dangling [Ptr] or borrow interior mutability errors.
    /// Run `cargo` with options `+nightly -Zbuild-std -Zbuild-std-features="debug_refcell"`
    /// to enable printing the interior mutability violation locations.
    #[track_caller]
    pub fn deref_mut(&self, ctx: &'a Context) -> RefMut<'a, T> {
        T::get_arena(ctx)
            .get(self.idx)
            .expect("Dangling Ptr deref_mut")
            .borrow_mut()
    }

    /// Try and borrow the inner [RefCell] and return a [Ref] to the pointee.
    /// The borrow is live as long as the returned [Ref] lives.
    /// If [Ptr] is dangling or already mutably borrowed, an [Error](crate::result::Error)
    /// with [DanglingPtrDerefError] or [BorrowError](core::cell::BorrowError) is returned.
    pub fn try_deref(&self, ctx: &'a Context) -> Result<Ref<'a, T>> {
        T::get_arena(ctx)
            .get(self.idx)
            .ok_or_else(|| arg_error_noloc!(DanglingPtrDerefError))?
            .try_borrow()
            .map_err(|err| arg_error_noloc!(err))
    }

    /// Try and mutably borrow the inner [RefCell] and return a [RefMut] to the pointee.
    /// The borrow is live as long as the returned [RefMut] lives.
    /// If [Ptr] is dangling or already borrowed, an [Error](crate::result::Error)
    /// with [DanglingPtrDerefError] or [BorrowMutError](core::cell::BorrowMutError) is returned.
    pub fn try_deref_mut(&self, ctx: &'a Context) -> Result<RefMut<'a, T>> {
        T::get_arena(ctx)
            .get(self.idx)
            .ok_or_else(|| arg_error_noloc!(DanglingPtrDerefError))?
            .try_borrow_mut()
            .map_err(|err| arg_error_noloc!(err))
    }

    /// PLIRON: dense arena slot ordinal (`ArenaIndex` index component,
    /// low 32 of `as_ffi`) — indexes the columnar side tables
    /// (`pliron_ir_opt::state::ColMap`/`ColSet`). Includes no version
    /// bits: callers storing the `Ptr` itself (as column entries do)
    /// detect stale slots by key equality.
    #[inline]
    pub fn ord(&self) -> usize {
        self.idx.ffi() as u32 as usize
    }

    /// Create a unique (to the arena) name based on the arena index.
    pub(crate) fn make_name(&self, name_base: &str) -> Identifier {
        let idx = format!("{}", self.idx);
        (name_base.to_string() + &idx).try_into().unwrap()
    }
}

impl<T: ArenaObj> Clone for Ptr<T> {
    fn clone(&self) -> Ptr<T> {
        *self
    }
}

impl<T: ArenaObj> Copy for Ptr<T> {}

impl<T: ArenaObj> PartialEq for Ptr<T> {
    fn eq(&self, other: &Self) -> bool {
        self.idx == other.idx
    }
}

impl<T: ArenaObj> Eq for Ptr<T> {}

impl<T: ArenaObj + 'static> Hash for Ptr<T> {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.idx.hash(state);
    }
}

impl<T: ArenaObj + Printable> Printable for Ptr<T> {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        self.deref(ctx).fmt(ctx, state, f)
    }
}

impl<T: ArenaObj + Verify> Verify for Ptr<T> {
    fn verify(&self, ctx: &Context) -> Result<()> {
        self.deref(ctx).verify(ctx)
    }
}

#[doc(hidden)]
/// Declaration of a static [Identifier] for use as a dictionary key.
#[derive(Eq, PartialEq, Debug, Clone)]
pub struct DictKeyId {
    /// The [Identifier] itself.
    pub id: Identifier,
    /// The file where this key was declared.
    pub file: &'static str,
    /// The line where this key was declared.
    pub line: u32,
    /// The column where this key was declared.
    pub column: u32,
}

/// These represent registrations that happen automatically at link time.
/// Every dialect, op, type, and attribute that are linked into your code
/// will register themselves using this type.
pub type ContextRegistration = fn(&mut Context);

#[doc(hidden)]
/// `pliron` uses dictionaries indexed by static [Identifier]s in many places,
/// such as [Context::aux_data_map], and the states of [Printable](crate::printable::State)
/// and [Parsable](crate::parsable::State). To avoid collisions in these [Identifier]s,
/// we use the [crate::dict_key!] macro to verify that all such keys declared using the macro
/// are unique. The macro adds the keys to this static slice, which is then verified
/// when a [Context] is created.
#[cfg(not(target_family = "wasm"))]
pub mod statics {
    use super::*;

    #[::pliron::linkme::distributed_slice]
    #[linkme(crate = ::pliron::linkme)]
    pub static DICT_KEY_IDS: [DictKeyId];

    pub fn get_dict_key_ids() -> impl Iterator<Item = &'static DictKeyId> {
        DICT_KEY_IDS.iter()
    }

    #[::pliron::linkme::distributed_slice]
    #[linkme(crate = ::pliron::linkme)]
    pub static CONTEXT_REGISTRATIONS: [ContextRegistration];

    pub fn get_context_registrations() -> impl Iterator<Item = &'static ContextRegistration> {
        CONTEXT_REGISTRATIONS.iter()
    }
}

#[cfg(target_family = "wasm")]
pub mod statics {
    use super::*;
    use crate::InventoryWrapper;

    ::pliron::inventory::collect!(InventoryWrapper<DictKeyId>);

    pub fn get_dict_key_ids() -> impl Iterator<Item = &'static DictKeyId> {
        ::pliron::inventory::iter::<InventoryWrapper<DictKeyId>>().map(|llw| llw.0)
    }

    ::pliron::inventory::collect!(InventoryWrapper<ContextRegistration>);

    pub fn get_context_registrations() -> impl Iterator<Item = &'static ContextRegistration> {
        ::pliron::inventory::iter::<InventoryWrapper<ContextRegistration>>().map(|llw| llw.0)
    }
}

pub use statics::*;

#[doc(hidden)]
pub static DICT_KEYS_VERIFIER: LazyLock<Result<()>> = LazyLock::new(verify_dict_keys);

#[doc(hidden)]
/// Collect `(owner, __all_verifiers)` entries into an ordered verifier map.
///
/// Each owner (op/type/attribute) can contribute verifiers through multiple interfaces.
/// This helper preserves interface dependency order (as returned by each `__all_verifiers`
/// function) while deduplicating verifier function pointers.
pub(crate) fn collect_deduped_interface_verifiers<Id, AllVerifiers, Verifier>(
    interface_verifiers: impl Iterator<Item = &'static &'static [(Id, AllVerifiers)]>,
) -> HMap<Id, Vec<Verifier>>
where
    Id: Eq + Hash + Clone + 'static,
    AllVerifiers: Fn() -> Vec<Verifier> + Clone + 'static,
    Verifier: Eq + Hash + Clone,
{
    let mut grouped = IMap::default();
    for entry in interface_verifiers.flat_map(|it| it.iter()) {
        let (id, all_verifiers_for_interface) = entry;
        grouped
            .entry(id.clone())
            .and_modify(|verifiers: &mut Vec<AllVerifiers>| {
                verifiers.push(all_verifiers_for_interface.clone())
            })
            .or_insert(vec![all_verifiers_for_interface.clone()]);
    }

    // Remove duplicates (best effort as rustc may inline functions, resulting in different pointers).
    // Relies on `__all_verifiers` returning the super-verifiers followed by self verifier
    // to ensure that super-interfaces are verified first.
    grouped
        .into_iter()
        .map(|(id, verifiers)| {
            let mut dedupd_verifiers = Vec::new();
            let mut seen = HSet::default();
            for verifier_fn_list in verifiers {
                for verifier in verifier_fn_list() {
                    if seen.insert(verifier.clone()) {
                        dedupd_verifiers.push(verifier);
                    }
                }
            }
            (id, dedupd_verifiers)
        })
        .collect()
}

#[doc(hidden)]
/// Verify that all dictionary keys are unique. This is called when a [Context] is created.
/// If any duplicate keys are found, a panic is raised with the file, line, and column
/// information of the duplicate keys.
pub fn verify_dict_keys() -> Result<()> {
    let mut seen: HMap<Identifier, (&'static str, u32, u32)> = HMap::default();
    for key in get_dict_key_ids() {
        if let Some((file, line, column)) = seen.get(&key.id) {
            return verify_err_noloc!(
                "Duplicate dictionary key \"{}\" declared in {}:{}:{} and {}:{}:{}",
                key.id,
                file,
                line,
                column,
                key.file,
                key.line,
                key.column
            );
        }
        seen.insert(key.id.clone(), (key.file, key.line, key.column));
    }
    Ok(())
}

/// A macro to declare a static [Identifier] for use as a dictionary key.
///
/// Usage:
/// ```
/// # use pliron::dict_key;
/// dict_key!(MY_KEY, "my_key");
/// let mut ctx = pliron::context::Context::new();
/// let aux_data_index = ctx.aux_data.insert(Box::new(42));
/// ctx.aux_data_map.insert(MY_KEY.clone(), aux_data_index);
/// assert_eq!(ctx.aux_data[aux_data_index].downcast_ref::<i32>(), Some(&42));
/// assert_eq!(ctx.aux_data_map[&MY_KEY], aux_data_index);
/// ```
/// Here, `MY_KEY` is the name of the static variable, and `"my_key"` is the
/// string value of the [Identifier]. The macro will create a static variable
/// of type [Identifier] with the name `MY_KEY`.
#[macro_export]
macro_rules! dict_key {
    (   $(#[$outer:meta])*
        $decl:ident, $name:literal
    ) => {
        // Create a static variable linked to the DICT_KEY_IDS slice
        // to ensure that all keys are unique.
        // The static variable is created in a separate anonymous module.
        const _: () = {
            #[cfg_attr(not(target_family = "wasm"),
                ::pliron::linkme::distributed_slice(::pliron::context::DICT_KEY_IDS), linkme(crate = ::pliron::linkme))]
            pub static $decl: ::pliron::context::DictKeyId = ::pliron::context::DictKeyId {
                id: $crate::ident!($name),
                file: file!(),
                line: line!(),
                column: column!(),
            };

            #[cfg(target_family = "wasm")]
            ::pliron::inventory::submit! {
                ::pliron::InventoryWrapper(&$decl)
            }
        };
        $(#[$outer])*
        // Create a static variable with the provided name to access the identifier.
        pub static $decl: ::pliron::identifier::Identifier = $crate::ident!($name);
    };
}

/// A macro to register a [ContextRegistration]. The argument function
/// will be called with a mutable reference to the [Context] when a [Context] is created.
/// Use this outside of any function (e.g. in the module scope).
///
/// Usage:
/// ```
/// use pliron::context_registration;
/// context_registration!(my_registration_fn);
/// fn my_registration_fn(_: &mut pliron::context::Context) {}
/// ```
/// Here, `my_registration_fn` is a function matching [ContextRegistration].
#[macro_export]
macro_rules! context_registration {
    (   $(#[$outer:meta])*
        $registration:expr
    ) => {
        const _: () = {
            $(#[$outer])*
            #[cfg_attr(not(target_family = "wasm"),
                ::pliron::linkme::distributed_slice(::pliron::context::CONTEXT_REGISTRATIONS), linkme(crate = ::pliron::linkme))]
            static CONTEXT_REGISTRATION: ::pliron::context::ContextRegistration = $registration;

            #[cfg(target_family = "wasm")]
            ::pliron::inventory::submit! {
                ::pliron::InventoryWrapper(&CONTEXT_REGISTRATION)
            }
        };
    };
}

// PLIRON: measurement-only attr-machinery tallies, one line per context
// drop when PLIRON_ATTR_STATS is set (the last line of a compile carries
// the process totals — counters are cumulative).
impl Drop for Context {
    fn drop(&mut self) {
        if crate::attribute::attr_stats_on() {
            // Only print the key table once — at the last context drop
            // of the process the counters are final; printing per drop
            // floods stderr on multi-CGU compiles. Cheap approximation:
            // print when the set count stops changing (print always; the
            // consumer takes the LAST attrstats block).
            #[cfg(feature = "std")]
            {
                use core::sync::atomic::Ordering::Relaxed;
                std::eprintln!(
                    "attrstats set {} hit {} miss {} promote {}",
                    crate::attribute::ATTR_STATS_SET.load(Relaxed),
                    crate::attribute::ATTR_STATS_HIT.load(Relaxed),
                    crate::attribute::ATTR_STATS_MISS.load(Relaxed),
                    crate::attribute::ATTR_STATS_PROMOTE.load(Relaxed),
                );
                let keys = crate::attribute::attr_stats_dump_keys();
                if !keys.is_empty() {
                    std::eprintln!("attrkeys\n{keys}");
                }
            }
        }
    }
}
