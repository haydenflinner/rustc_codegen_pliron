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

/// PLIRON: backing store for one `IrMapping` key space. `Dense` covers a
/// caller-provided ordinal range with a `Vec` and routes out-of-range keys
/// to `spill`; `Hash` is the upstream behavior for unbounded maps.
#[derive(Debug)]
enum Tab<K: OrdKey, V: Copy> {
    Hash(HMap<K, V>),
    Dense {
        lo: usize,
        slots: Vec<Option<V>>,
        spill: HMap<K, V>,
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
            return Tab::Hash(HMap::default());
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
                h.insert(k, v);
            }
            Tab::Dense { lo, slots, spill } => match slots.get_mut(k.ord_key().wrapping_sub(*lo)) {
                Some(s) => *s = Some(v),
                None => {
                    spill.insert(k, v);
                }
            },
        }
    }

    fn get(&self, k: K) -> Option<V> {
        match self {
            Tab::Hash(h) => h.get(&k).copied(),
            Tab::Dense { lo, slots, spill } => match slots.get(k.ord_key().wrapping_sub(*lo)) {
                Some(&s) => s,
                None => spill.get(&k).copied(),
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
        }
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
    let (concrete_op, result_types, successors, num_regions, attributes, loc) = {
        let op_ref = op.deref(ctx);
        let successors: Vec<Ptr<BasicBlock>> = op_ref
            .successors(ctx)
            .map(|b| mapper.lookup_block_or_default(b))
            .collect();
        (
            Operation::concrete_op_info_in(op, ctx),
            op_ref.result_types(ctx).collect::<Vec<_>>(),
            successors,
            op_ref.num_regions(),
            op_ref.attributes().clone(),
            op_ref.loc(),
        )
    };

    // No operands yet: they are pushed, remapped, in `fill_operation`.
    // PLIRON: `Vec::new()`, not `Vec::with_capacity` — `Operation::new`
    // reads it as a slice only, so the capacity was a dead allocation.
    let new_op = Operation::new(
        ctx,
        concrete_op,
        result_types,
        Vec::new(),
        successors,
        num_regions,
    );
    {
        let mut new_ref = new_op.deref_mut(ctx);
        *new_ref.attributes_mut() = attributes;
        new_ref.set_loc(loc);
    }

    // Record the op and its results for later use.
    mapper.map_op(op, new_op);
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

    // Operands, remapped through the now-complete mapping, set in one
    // rewrite — a push per operand would rebuild the pool span each time.
    let operands: Vec<Value> = op
        .deref(ctx)
        .operands(ctx)
        .map(|v| mapper.lookup_value_or_default(v))
        .collect();
    Operation::set_operands(new_op, ctx, operands);

    // Clone the blocks of each region into the corresponding (empty) region of
    // the clone.
    let num_regions = op.deref(ctx).num_regions();
    for region_idx in 0..num_regions {
        let src_region = op.deref(ctx).get_region(ctx, region_idx);
        let dest_region = new_op.deref(ctx).get_region(ctx, region_idx);
        clone_region_into(src_region, dest_region, ctx, rewriter, mapper);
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
    let blocks: Vec<Ptr<BasicBlock>> = src_region.deref(ctx).iter(ctx).collect();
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
    let mut rewriter = ScopedRewriter::new(rewriter, OpInsertionPoint::Unset);

    // Phase 1: create the clone blocks and their arguments, and record them.
    for &src_block in blocks {
        let (arg_types, label, attrs, loc) = {
            let block_ref = src_block.deref(ctx);
            let arg_types: Vec<_> = block_ref.arguments(ctx).map(|arg| arg.get_type(ctx)).collect();
            (
                arg_types,
                block_ref.label.clone(),
                block_ref.attributes().clone(),
                block_ref.loc(),
            )
        };
        let new_block = rewriter.create_block(
            ctx,
            BlockInsertionPoint::AtRegionEnd(dest_region),
            label,
            arg_types,
        );

        {
            let mut new_ref = new_block.deref_mut(ctx);
            *new_ref.attributes_mut() = attrs;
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
    // The op list is collected once here and reused by phase 3.
    let mut block_ops: Vec<Vec<Ptr<Operation>>> = Vec::with_capacity(blocks.len());
    for &src_block in blocks {
        let new_block = mapper
            .lookup_block(src_block)
            .expect("block was mapped in phase one");
        rewriter.set_insertion_point(OpInsertionPoint::AtBlockEnd(new_block));
        block_ops.push(src_block.deref(ctx).iter(ctx).collect());
        for &src_op in block_ops.last().unwrap() {
            let shell = clone_op_shell(src_op, ctx, mapper);
            rewriter.append_operation(ctx, shell);
        }
    }

    // Phase 3: add operands and clone nested regions, now that every op result
    // in `blocks` is recorded.
    for ops in &block_ops {
        for &src_op in ops {
            fill_operation(src_op, ctx, &mut rewriter, mapper);
        }
    }
}
