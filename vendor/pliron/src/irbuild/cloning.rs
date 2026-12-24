// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Cloning IR entities with a value / block / op remapping.
//!
//! An [IrMapping] records, for every original IR entity, the clone that stands
//! in for it. Cloning an [Operation] rewrites each operand and successor through
//! the mapping; anything *not* in the mapping is left unchanged. This means that
//! uses of values defined outside the cloned scope will continue referring to the
//! originals.
//!
//! Cloning is **order-independent**, achieved conceptually in two passes.
//! 1. Clone and map (original -> cloned) definitions first. Definitions are
//!    op results, block arguments and basic blocks. The clones are just a "shell":
//!    they do not have any uses (operands / successors).
//! 2. Add mapped uses (operands / successors) to the cloned shell operations and
//!    clone nested regions.
//!
//! So a reference that points "forward" (a branch to a later block, or an operand
//! whose def isn't cloned yet) still resolves to its clone.
//!
//! New blocks and ops are inserted through a [Rewriter], so any listener it
//! carries is notified.

use alloc::vec::Vec;
use alloc::vec;

use crate::{
    basic_block::BasicBlock,
    context::{Context, Ptr, private::ArenaObj},
    irbuild::{
        inserter::{BlockInsertionPoint, Inserter, OpInsertionPoint},
        rewriter::{Rewriter, ScopedRewriter},
    },
    linked_list::ContainsLinkedList,
    location::Located,
    operation::Operation,
    region::Region,
    r#type::Typed,
    utils::table::HMap,
    value::Value,
};

/// PLIRON: key into a dense [`Tab`] — a per-Context arena/value ordinal.
trait OrdKey: Copy + Eq + core::hash::Hash {
    fn ord_key(&self) -> usize;
}

impl OrdKey for Value {
    fn ord_key(&self) -> usize {
        self.val_uid as usize
    }
}

impl<T: ArenaObj + 'static> OrdKey for Ptr<T> {
    fn ord_key(&self) -> usize {
        self.ord()
    }
}

/// PLIRON: a key span wider than this pays more zeroing than hashing.
const MAX_DENSE: usize = 1 << 18;

/// PLIRON: a hash key that hashes only its ordinal ([`OrdKey`]) and
/// compares whole: the same map as keying on `K`, one multiply to hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByOrd<K>(K);

impl<K: OrdKey> core::hash::Hash for ByOrd<K> {
    fn hash<H: core::hash::Hasher>(&self, h: &mut H) {
        h.write_usize(self.0.ord_key());
    }
}

/// PLIRON: backing store for one `IrMapping` key space. `Dense` covers a
/// caller-provided ordinal range with a `Vec` and routes out-of-range keys
/// to `spill`; `Hash` is the upstream behavior for unbounded maps (sized
/// up front from the expected key count when there is one).
#[derive(Debug)]
enum Tab<K: OrdKey, V: Copy> {
    Hash(HMap<ByOrd<K>, V>),
    Dense {
        lo: usize,
        slots: Vec<Option<V>>,
        spill: HMap<ByOrd<K>, V>,
    },
}

impl<K: OrdKey, V: Copy> Default for Tab<K, V> {
    fn default() -> Self {
        Tab::Hash(HMap::default())
    }
}

impl<K: OrdKey, V: Copy> Tab<K, V> {
    fn dense(lo: usize, hi: usize, count: usize) -> Self {
        let span = hi.saturating_sub(lo) + 1;
        // Wide-sparse spans zero far more than they hold: hash instead.
        if span > MAX_DENSE || span > count.saturating_mul(8) + 256 {
            return Tab::Hash(HMap::with_capacity(count));
        }
        Tab::Dense {
            lo,
            slots: vec![None; span],
            spill: HMap::default(),
        }
    }

    fn insert(&mut self, k: K, v: V) {
        match self {
            Tab::Hash(h) => {
                h.insert(ByOrd(k), v);
            }
            Tab::Dense { lo, slots, spill } => match slots.get_mut(k.ord_key().wrapping_sub(*lo)) {
                Some(s) => *s = Some(v),
                None => {
                    spill.insert(ByOrd(k), v);
                }
            },
        }
    }

    fn get(&self, k: K) -> Option<V> {
        match self {
            Tab::Hash(h) => h.get(&ByOrd(k)).copied(),
            Tab::Dense { lo, slots, spill } => match slots.get(k.ord_key().wrapping_sub(*lo)) {
                Some(&s) => s,
                None => spill.get(&ByOrd(k)).copied(),
            },
        }
    }
}

/// Mapping between IR entities
#[derive(Debug, Default)]
pub struct IrMapping {
    values: Tab<Value, Value>,
    blocks: Tab<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    ops: Tab<Ptr<Operation>, Ptr<Operation>>,
    /// PLIRON: see [`IrMapping::skip_top_ops`].
    skip_ops: bool,
}

impl IrMapping {
    /// Create an empty mapping.
    pub fn new() -> Self {
        Self::default()
    }

    /// PLIRON: an empty mapping whose keys will live inside the given
    /// ordinal spans (value uids, op ords, block ords — `Ptr::ord`,
    /// `Value::uid`), each with an expected key count to bound the dense
    /// range's fill ratio. Keys outside a span still work, just hashed.
    /// Bounds need only cover the common case, never exactness.
    pub fn bounded(
        v: (usize, usize, usize),
        o: (usize, usize, usize),
        b: (usize, usize, usize),
    ) -> Self {
        Self {
            values: Tab::dense(v.0, v.1, v.2),
            blocks: Tab::dense(b.0, b.1, b.2),
            ops: Tab::dense(o.0, o.1, o.2),
            skip_ops: false,
        }
    }

    /// PLIRON: the next [`clone_blocks_into_pairs`] does not record the
    /// ops of the blocks it is given (ops of nested regions still are);
    /// the caller reads them from the pairs it returns. A caller that
    /// looks up only a few ops saves an insert per cloned op.
    pub fn skip_top_ops(&mut self) {
        self.skip_ops = true;
    }

    /// Record that `from` maps to `to`. Overwrites any existing entry.
    pub fn map_value(&mut self, from: Value, to: Value) {
        self.values.insert(from, to);
    }

    /// Record that `from` maps to `to`. Overwrites any existing entry.
    pub fn map_block(&mut self, from: Ptr<BasicBlock>, to: Ptr<BasicBlock>) {
        self.blocks.insert(from, to);
    }

    /// Record that `from` maps to `to`. Overwrites any existing entry.
    pub fn map_op(&mut self, from: Ptr<Operation>, to: Ptr<Operation>) {
        self.ops.insert(from, to);
    }

    /// Look up mapping for value `from`.
    pub fn lookup_value(&self, from: Value) -> Option<Value> {
        self.values.get(from)
    }

    /// Look up mapping for block `from`.
    pub fn lookup_block(&self, from: Ptr<BasicBlock>) -> Option<Ptr<BasicBlock>> {
        self.blocks.get(from)
    }

    /// Look up mapping for op `from`.
    pub fn lookup_op(&self, from: Ptr<Operation>) -> Option<Ptr<Operation>> {
        self.ops.get(from)
    }

    /// Look up mapping for value `from`. If none exists, returns `from`.
    pub fn lookup_value_or_default(&self, from: Value) -> Value {
        self.lookup_value(from).unwrap_or(from)
    }

    /// Look up mapping for block `from`. If none exists, returns `from`.
    pub fn lookup_block_or_default(&self, from: Ptr<BasicBlock>) -> Ptr<BasicBlock> {
        self.lookup_block(from).unwrap_or(from)
    }
}

/// Clone `op` (and the contents of its regions).
///
/// * Uses `mapper` for remapping operands and successors.
/// * Updates `mapper` with new clones.
///
/// The returned [Operation] is **unlinked** (i.e., not inserted in any block).
///
/// See module docs for algorithm details.
pub fn clone_operation(
    op: Ptr<Operation>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
) -> Ptr<Operation> {
    let new_op = clone_op_shell(op, ctx, mapper);
    fill_operation(op, ctx, rewriter, mapper);
    new_op
}

/// Phase one of cloning an op:
/// 1. Build its clone with the right result types, successors and (empty) regions
///    but **no operands**
/// 2. Record the op and its results in `mapper`.
///
/// Note: Successors are already safe to remap: when cloning a block list, every clone
/// block is created and recorded before any op shell is built. This implementation detail
/// deviates from the conceptual algorithm described in the module doc.
///
/// The returned op is **unlinked**.
fn clone_op_shell(op: Ptr<Operation>, ctx: &mut Context, mapper: &mut IrMapping) -> Ptr<Operation> {
    let mut rty = Vec::new();
    let mut succ = Vec::new();
    clone_op_shell_buf(op, ctx, mapper, &mut rty, &mut succ, true)
}

/// `clone_op_shell` reusing caller-owned `result_types`/`successors`
/// buffers and copying the op's raw `op_attr_pool` span directly via
/// `extend_from_within` (same `Context`, so interned key ids and
/// `AttrInstId` handles are identical — no `AttributeDict` clone).
fn clone_op_shell_buf(
    op: Ptr<Operation>,
    ctx: &mut Context,
    mapper: &mut IrMapping,
    result_types: &mut Vec<crate::r#type::TypeHandle>,
    successors: &mut Vec<Ptr<BasicBlock>>,
    rec_op: bool,
) -> Ptr<Operation> {
    let (concrete_op, num_regions, src_attrs, loc) = {
        let op_ref = op.deref(ctx);
        result_types.clear();
        result_types.extend(op_ref.result_types(ctx));
        successors.clear();
        successors.extend(
            op_ref
                .successors(ctx)
                .map(|b| mapper.lookup_block_or_default(b)),
        );
        (
            Operation::kind_id_in(op, ctx),
            op_ref.num_regions(),
            op_ref.attrs,
            op_ref.loc(),
        )
    };

    // No operands yet: they are pushed, remapped, in `fill_operation`.
    // PLIRON: empty slice `&[]` — `Operation::new` reads it as a slice
    // only, paying no per-op intermediate allocation.
    let new_op = Operation::new_kid(
        ctx,
        concrete_op,
        result_types.as_slice(),
        &[] as &[Value],
        successors.as_slice(),
        num_regions,
    );
    {
        let mut new_ref = new_op.deref_mut(ctx);
        if src_attrs.len > 0 {
            let mut pool = ctx.op_attr_pool.borrow_mut();
            let new_off = pool.len() as u32;
            pool.extend_from_within(src_attrs.range());
            new_ref.attrs = crate::operation::OpSpan {
                off: new_off,
                len: src_attrs.len,
            };
        }
        new_ref.set_loc(loc);
    }

    // Record the op and its results for later use.
    if rec_op {
        mapper.map_op(op, new_op);
    }
    let old_ref = op.deref(ctx);
    let new_ref = new_op.deref(ctx);
    for (old, new) in old_ref.results(ctx).zip(new_ref.results(ctx)) {
        mapper.map_value(old, new);
    }

    new_op
}

/// Phase two of cloning an op: add the clone's operands and clone the contents
/// of its nested regions.
fn fill_operation(
    op: Ptr<Operation>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
) {
    let new_op = mapper
        .lookup_op(op)
        .expect("op shell must be created before it is filled");
    let mut operands = Vec::new();
    fill_operation_buf(op, new_op, ctx, rewriter, mapper, &mut operands);
}

fn fill_operation_buf(
    op: Ptr<Operation>,
    new_op: Ptr<Operation>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
    operands: &mut Vec<Value>,
) {
    // Operands, remapped through the now-complete mapping, set in one
    // rewrite — a push per operand would rebuild the pool span each time.
    operands.clear();
    operands.extend(
        op.deref(ctx)
            .operands(ctx)
            .map(|v| mapper.lookup_value_or_default(v)),
    );
    Operation::set_operands(new_op, ctx, operands.as_slice());

    // Clone the blocks of each region into the corresponding (empty) region of
    // the clone.
    let num_regions = op.deref(ctx).num_regions();
    if num_regions > 0 {
        for region_idx in 0..num_regions {
            let src_region = op.deref(ctx).get_region(ctx, region_idx);
            let dest_region = new_op.deref(ctx).get_region(ctx, region_idx);
            clone_region_into(src_region, dest_region, ctx, rewriter, mapper);
        }
    }
}

/// Clone every block of `src_region` into `dest_region`, appending at its end.
///
/// * Uses `mapper` for remapping operands and successors.
/// * Updates `mapper` with new clones.
///
/// See module docs for algorithm details.
pub fn clone_region_into(
    src_region: Ptr<Region>,
    dest_region: Ptr<Region>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
) {
    let blocks: Vec<Ptr<BasicBlock>> = src_region.deref(ctx).collect_vec(ctx);
    clone_blocks_into(&blocks, dest_region, ctx, rewriter, mapper);
}

/// Clone `blocks` (and their operations) into `dest_region`, appending at its end
/// in the given order.
///
/// * Uses `mapper` for remapping operands and successors.
/// * Updates `mapper` with new clones.
///
/// See module docs for algorithm details.
pub fn clone_blocks_into(
    blocks: &[Ptr<BasicBlock>],
    dest_region: Ptr<Region>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
) {
    let mut op_pairs = Vec::new();
    clone_blocks_into_pairs(blocks, dest_region, ctx, rewriter, mapper, &mut op_pairs);
}

/// PLIRON: [`clone_blocks_into`] that also returns every `(source op,
/// clone)` pair of `blocks`, in block order then op order (nested
/// regions' ops not included).
pub fn clone_blocks_into_pairs(
    blocks: &[Ptr<BasicBlock>],
    dest_region: Ptr<Region>,
    ctx: &mut Context,
    rewriter: &mut dyn Rewriter,
    mapper: &mut IrMapping,
    op_pairs: &mut Vec<(Ptr<Operation>, Ptr<Operation>)>,
) {
    let rec_op = !core::mem::take(&mut mapper.skip_ops);
    op_pairs.clear();
    let mut rewriter = ScopedRewriter::new(rewriter, OpInsertionPoint::Unset);
    let mut arg_types: Vec<crate::r#type::TypeHandle> = Vec::new();

    // Phase 1: create the clone blocks and their arguments, and record them.
    for &src_block in blocks {
        let (label, attrs, loc) = {
            let block_ref = src_block.deref(ctx);
            arg_types.clear();
            arg_types.extend(block_ref.arguments(ctx).map(|arg| arg.get_type(ctx)));
            (
                block_ref.label.clone(),
                block_ref.attr_dict(),
                block_ref.loc(),
            )
        };
        let new_block = rewriter.create_block(
            ctx,
            BlockInsertionPoint::AtRegionEnd(dest_region),
            label,
            core::mem::take(&mut arg_types),
        );

        {
            let mut new_ref = new_block.deref_mut(ctx);
            new_ref.set_attr_dict(attrs);
            new_ref.set_loc(loc);
        }

        let src_ref = src_block.deref(ctx);
        let new_ref = new_block.deref(ctx);
        for (old, new) in src_ref.arguments(ctx).zip(new_ref.arguments(ctx)) {
            mapper.map_value(old, new);
        }

        mapper.map_block(src_block, new_block);
    }

    // Phase 2: create each block's op shells (no operands, empty regions) and
    // record their results, so later phases can refer to them in any order.
    // All `(src_op, new_op)` pairs are stored flat and reused by phase 3,
    // avoiding per-block Vec allocations and phase-3 `lookup_op` calls.
    let mut block_ops: Vec<Ptr<Operation>> = Vec::new();
    let mut result_types: Vec<crate::r#type::TypeHandle> = Vec::new();
    let mut successors: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut shells: Vec<Ptr<Operation>> = Vec::new();
    for &src_block in blocks {
        let new_block = mapper
            .lookup_block(src_block)
            .expect("block was mapped in phase one");
        rewriter.set_insertion_point(OpInsertionPoint::AtBlockEnd(new_block));
        block_ops.clear();
        src_block.deref(ctx).extend_vec(ctx, &mut block_ops);
        op_pairs.reserve(block_ops.len());
        shells.clear();
        for &src_op in &block_ops {
            let shell =
                clone_op_shell_buf(src_op, ctx, mapper, &mut result_types, &mut successors, rec_op);
            shells.push(shell);
            op_pairs.push((src_op, shell));
        }
        // PLIRON: the block's shells linked as one chain.
        rewriter.append_operations(ctx, &shells);
    }

    // Phase 3: add operands and clone nested regions, now that every op result
    // in `blocks` is recorded.
    let mut operands: Vec<Value> = Vec::new();
    for &(src_op, new_op) in op_pairs.iter() {
        fill_operation_buf(src_op, new_op, ctx, &mut rewriter, mapper, &mut operands);
    }
}
