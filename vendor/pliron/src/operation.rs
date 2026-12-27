// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! An operation is the basic unit of execution in the IR.
//! The general idea is similar to MLIR's
//! [Operation](https://mlir.llvm.org/docs/LangRef/#operations)

use alloc::{string::ToString, vec, vec::Vec};
use core::marker::PhantomData;
use thiserror::Error;

use crate::{
    attribute::{AttributeDict, verify_attr},
    basic_block::{BasicBlock, BasicBlockVerifyErr},
    builtin::{given_names, op_interfaces::IsTerminatorInterface},
    combine::{Parser, attempt, parser::char::spaces, token},
    common_traits::{Named, RcShare, Verify},
    context::{Arena, Context, Ptr, private::ArenaObj},
    graph::{
        self,
        dominance::DomInfo,
        walkers::{
            IRNode, WALKCONFIG_PREORDER_FORWARD,
            interruptible::{WalkResult, walk_advance, walk_break},
        },
    },
    identifier::Identifier,
    input_err,
    irfmt::{
        outlined::{self, parse_outlines, postparse_outline},
        parsers::{list_parser, location, spaced},
    },
    linked_list::{LinkedList, private},
    location::{CompactLoc, Location},
    op::{ConcreteOpInfo, Op, OpId, OpObj, op_impls},
    parsable::{self, Parsable, ParseResult, StateStream, StreamLocation},
    printable::{self, Printable},
    region::Region,
    result::Result,
    r#type::{TypeHandle, Typed},
    value::{
        DefNode, DefTrait, DefUseParticipant, DefiningEntity, Use, UseLinks, UseNode, Value,
    },
    verify_err, verify_error,
};

/// Represents the result of an [Operation].
pub(crate) struct OpResult {
    /// The def containing the list of this result's uses.
    pub(crate) def: DefNode<Value>,
    /// Unique ID of this value in [Context].
    pub(crate) val_uid: u64,
    /// [Type](crate::type::Type) of this operation result.
    pub(crate) ty: TypeHandle,
}

impl OpResult {
    /// Create a new OpResult with the given type and a new unique value ID from the context.
    pub(crate) fn new(ctx: &Context, ty: TypeHandle) -> OpResult {
        OpResult {
            def: DefNode::new(),
            val_uid: ctx.get_new_value_uid(),
            ty,
        }
    }

    /// Get the [Type](crate::type::Type) of this operation result.
    pub(crate) fn get_type(&self) -> TypeHandle {
        self.ty
    }

    /// Set the [Type](crate::type::Type) of this operation result.
    pub(crate) fn set_type(&mut self, ty: TypeHandle) {
        self.ty = ty;
    }

    /// Build a [Value] corresponding to this operation result.
    pub(crate) fn as_value(&self, op: Ptr<Operation>) -> Value {
        Value {
            defining_entity: DefiningEntity::Op(op),
            val_uid: self.val_uid,
        }
    }
}

impl Typed for OpResult {
    fn get_type(&self, _ctx: &Context) -> TypeHandle {
        self.get_type()
    }
}

/// Links an [Operation] with other operations and the container [BasicBlock]
/// PLIRON: next/prev moved to the dense [NodeLinks](crate::linked_list::NodeLinks)
/// table; only the container stays on the node.
#[derive(Default)]
struct BlockLinks {
    /// Parent block of this operation.
    parent_block: Option<Ptr<BasicBlock>>,
}

/// PLIRON: an (offset, length) pair into a Context-global flat pool —
/// the span representation op payload columns use instead of per-op
/// vectors (DoD step 5).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct OpSpan {
    pub(crate) off: u32,
    pub(crate) len: u32,
}

impl OpSpan {
    #[inline]
    pub(crate) fn range(&self) -> core::ops::Range<usize> {
        self.off as usize..(self.off + self.len) as usize
    }
}

/// Basic unit of execution. May or may not be in a [BasicBlock].
pub struct Operation {
    /// A [Ptr] to self.
    self_ptr: Ptr<Operation>,
    /// [Results](OpResult) defined by self. Inline up to the common
    /// [OpResult]s defined by self. PLIRON: span into
    /// `Context::op_result_pool`.
    pub(crate) results: OpSpan,
    /// [Operand]s used by self. PLIRON: span into
    /// `Context::op_operand_pool`.
    pub(crate) operands: OpSpan,
    /// Control-flow-graph successors. Branches carry ≤2.
    /// PLIRON: span into `Context::op_successor_pool`.
    pub(crate) successors: OpSpan,
    /// Links to the parent [BasicBlock] and
    /// previous and next [Operation]s in the block.
    block_links: BlockLinks,
    /// PLIRON: span of `(key_id, AttrInstId)` pairs into `Context::op_attr_pool`
    /// (8 bytes inline instead of a 48-byte `SmallMap` that spills on the 2nd attr).
    pub(crate) attrs: OpSpan,
    /// Regions contained inside this operation: a span into
    /// `Context::op_region_pool` (PLIRON, DoD step 5). Most ops hold a
    /// zero-length span.
    pub(crate) regions: OpSpan,
    /// Source location of this operation. PLIRON: compact (16 bytes, see
    /// [CompactLoc]); `Located` converts.
    loc: CompactLoc,
}

impl PartialEq for Operation {
    fn eq(&self, other: &Self) -> bool {
        self.self_ptr == other.self_ptr
    }
}

impl private::LinkedList for Operation {
    type ContainerType = BasicBlock;
    fn links_store(
        ctx: &Context,
    ) -> &core::cell::RefCell<Vec<crate::linked_list::NodeLinks<Self>>> {
        &ctx.op_links
    }
    fn set_container(&mut self, container: Option<Ptr<BasicBlock>>) {
        self.block_links.parent_block = container;
    }
    #[inline]
    fn on_link(ctx: &Context, node: Ptr<Self>, container: Ptr<BasicBlock>) {
        if Operation::is_tagged(node, ctx) {
            BasicBlock::tag_count_add(container, ctx, true);
        }
    }
    #[inline]
    fn on_unlink(ctx: &Context, node: Ptr<Self>, container: Ptr<BasicBlock>) {
        if Operation::is_tagged(node, ctx) {
            BasicBlock::tag_count_add(container, ctx, false);
        }
    }
}

impl Operation {
    /// PLIRON: tag `ptr` for the rest of its life. Every block keeps a
    /// count of the tagged ops linked in it ([BasicBlock::may_hold_tagged]),
    /// so a client that tags the ops it looks up per op (the backend tags
    /// every invoke) can skip blocks that hold none. A tag is never
    /// removed; an op allocated in the slot later starts untagged.
    pub fn tag(ptr: Ptr<Self>, ctx: &Context) {
        if Self::is_tagged(ptr, ctx) {
            return;
        }
        {
            let i = crate::linked_list::links_index(ptr);
            let mut t = ctx.op_tag.borrow_mut();
            if t.len() <= i {
                t.resize(i + 1, 0);
            }
            t[i] = ptr.idx.ffi();
        }
        let container = crate::linked_list::LinkedList::get_container(&*ptr.deref(ctx));
        if let Some(b) = container {
            BasicBlock::tag_count_add(b, ctx, true);
        }
    }

    /// PLIRON: whether [Operation::tag] was called on `ptr`.
    #[inline]
    pub fn is_tagged(ptr: Ptr<Self>, ctx: &Context) -> bool {
        let t = ctx.op_tag.borrow();
        if t.is_empty() {
            return false;
        }
        t.get(crate::linked_list::links_index(ptr)) == Some(&ptr.idx.ffi())
    }
}

impl LinkedList for Operation {
    fn get_container(&self) -> Option<Ptr<BasicBlock>> {
        self.block_links.parent_block
    }
}

/// PLIRON: source selector for [`PoolIter`] — which context pool backs
/// the span and how an element maps to the yielded item. `O` is the
/// owning entity (an op for results/operands, a block for args).
pub(crate) trait PoolSrc<'a, O>: Clone + Copy {
    type Item;
    fn get(ctx: &'a Context, owner: O, span: OpSpan, i: usize) -> Option<Self::Item>;
}

/// PLIRON: re-borrowing iterator over an entity pool span — no
/// allocation per call. The pools are append-only: elements a span
/// covered are never overwritten (rewrites allocate fresh spans), so
/// the iterator yields exactly what `collect::<Vec>().into_iter()`
/// did, even if the operation is rewritten mid-iteration.
#[derive(Clone)]
pub(crate) struct PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
    ctx: &'a Context,
    owner: O,
    span: OpSpan,
    front: u32,
    back: u32,
    _s: PhantomData<S>,
}

impl<'a, S, O> PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
    pub(crate) fn new(ctx: &'a Context, owner: O, span: OpSpan) -> Self {
        PoolIter {
            ctx,
            owner,
            span,
            front: 0,
            back: span.len,
            _s: PhantomData,
        }
    }
}

impl<'a, S, O> Iterator for PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
    type Item = S::Item;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        let it = S::get(self.ctx, self.owner, self.span, self.front as usize);
        self.front += 1;
        it
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let r = (self.back - self.front) as usize;
        (r, Some(r))
    }
}

impl<'a, S, O> DoubleEndedIterator for PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        self.back -= 1;
        S::get(self.ctx, self.owner, self.span, self.back as usize)
    }
}

impl<'a, S, O> ExactSizeIterator for PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
}
impl<'a, S, O> core::iter::FusedIterator for PoolIter<'a, S, O>
where
    S: PoolSrc<'a, O>,
    O: Clone + Copy,
{
}

macro_rules! pool_src {
    ($name:ident, $item:ty, $pool:ident, $elem:ty, $map:expr) => {
        #[derive(Clone, Copy)]
        pub(crate) struct $name;
        impl<'a> PoolSrc<'a, Ptr<Operation>> for $name {
            type Item = $item;
            #[inline]
            fn get(
                ctx: &'a Context,
                op: Ptr<Operation>,
                span: OpSpan,
                i: usize,
            ) -> Option<Self::Item> {
                let f: fn(&$elem, &'a Context, Ptr<Operation>) -> $item = $map;
                ctx.$pool
                    .borrow()
                    .get(span.off as usize + i)
                    .map(|e| f(e, ctx, op))
            }
        }
    };
}

pool_src!(ResVal, Value, op_result_pool, OpResult, |e, _ctx, op| e
    .as_value(op));
pool_src!(
    ResTy,
    TypeHandle,
    op_result_pool,
    OpResult,
    |e, _ctx, _op| e.ty
);
pool_src!(
    OpdVal,
    Value,
    op_operand_pool,
    Operand<Value>,
    |e, _ctx, _op| e.get_def()
);
pool_src!(
    OpdUse,
    Use<Value>,
    op_operand_pool,
    Operand<Value>,
    |e, _ctx, op| e.as_use(op)
);
pool_src!(
    OpdTy,
    TypeHandle,
    op_operand_pool,
    Operand<Value>,
    |e, ctx, _op| e.get_def().get_type(ctx)
);
pool_src!(
    SuccBlk,
    Ptr<BasicBlock>,
    op_successor_pool,
    Operand<Ptr<BasicBlock>>,
    |e, _ctx, _op| e.get_def()
);
pool_src!(
    SuccUse,
    Use<Ptr<BasicBlock>>,
    op_successor_pool,
    Operand<Ptr<BasicBlock>>,
    |e, _ctx, op| e.as_use(op)
);
pool_src!(RegPtr, Ptr<Region>, op_region_pool, Ptr<Region>, |e, _ctx, _op| {
    *e
});

impl Operation {
    /// Create a new, unlinked (i.e., not in a basic block) operation.
    /// PLIRON: the operand/result/successor lists are generic over
    /// `AsRef` slices, so fixed-arity constructors pass stack arrays
    /// (`&[lhs, rhs]`) and pay no per-op intermediate allocation; owned
    /// `Vec`s still work unchanged.
    pub fn new(
        ctx: &mut Context,
        concrete_op: ConcreteOpInfo,
        result_types: impl AsRef<[TypeHandle]>,
        operands: impl AsRef<[Value]>,
        successors: impl AsRef<[Ptr<BasicBlock>]>,
        num_regions: usize,
    ) -> Ptr<Operation> {
        let kid = ctx.intern_op_kind(concrete_op);
        Self::new_kid(ctx, kid, result_types, operands, successors, num_regions)
    }

    /// PLIRON: [`Operation::new`] for an op kind already interned in this
    /// `Context` (`kind_id_in` of an existing op: cloning), skipping the
    /// `TypeId` hash lookup.
    pub(crate) fn new_kid(
        ctx: &mut Context,
        kid: u16,
        result_types: impl AsRef<[TypeHandle]>,
        operands: impl AsRef<[Value]>,
        successors: impl AsRef<[Ptr<BasicBlock>]>,
        num_regions: usize,
    ) -> Ptr<Operation> {
        let result_types = result_types.as_ref();
        let operands = operands.as_ref();
        let successors = successors.as_ref();
        let f = |self_ptr: Ptr<Operation>| Operation {
            self_ptr,
            results: OpSpan::default(),
            operands: OpSpan::default(),
            successors: OpSpan::default(),
            block_links: BlockLinks::default(),
            attrs: OpSpan::default(),
            regions: OpSpan::default(),
            loc: CompactLoc::UNKNOWN,
        };

        // Create the new Operation.
        // PLIRON: concrete_op lives only in `ctx.op_kind` (not duplicated on
        // each Operation slot).
        let newop = Self::alloc_with_kid(ctx, kid, f);
        // PLIRON: results/operands/successors push straight into the
        // global pools (one borrow per kind, no intermediate Vec) and
        // operand creation shares one `use_links` borrow per span.
        let results_span = {
            let mut pool = ctx.op_result_pool.borrow_mut();
            pool.reserve(result_types.len());
            let off = pool.len() as u32;
            for &ty in result_types {
                pool.push(OpResult::new(ctx, ty));
            }
            OpSpan {
                off,
                len: pool.len() as u32 - off,
            }
        };
        newop.deref_mut(ctx).results = results_span;
        let operands_span = {
            let mut pool = ctx.op_operand_pool.borrow_mut();
            let mut links = ctx.use_links.borrow_mut();
            pool.reserve(operands.len());
            let off = pool.len() as u32;
            for def in operands.iter() {
                pool.push(Operand::new(ctx, *def, newop, &mut links));
            }
            OpSpan {
                off,
                len: pool.len() as u32 - off,
            }
        };
        newop.deref_mut(ctx).operands = operands_span;
        let successors_span = {
            let mut pool = ctx.op_successor_pool.borrow_mut();
            let mut links = ctx.use_links.borrow_mut();
            pool.reserve(successors.len());
            let off = pool.len() as u32;
            for def in successors.iter() {
                pool.push(Operand::new(ctx, *def, newop, &mut links));
            }
            OpSpan {
                off,
                len: pool.len() as u32 - off,
            }
        };
        newop.deref_mut(ctx).successors = successors_span;
        // PLIRON: no region list to build for the common region-less op
        // (the same empty span at the pool's end).
        newop.deref_mut(ctx).regions = if num_regions == 0 {
            OpSpan {
                off: ctx.op_region_pool.borrow().len() as u32,
                len: 0,
            }
        } else {
            let new_regions: Vec<Ptr<Region>> = (0..num_regions)
                .map(|_| Region::new(ctx, newop))
                .collect();
            Self::alloc_region_span(ctx, new_regions)
        };

        newop
    }

    /// PLIRON: the op's [`Location::Dbg`] index, 0 when it has none.
    #[inline]
    pub fn dbg_loc(&self) -> u32 {
        self.loc.dbg()
    }

    /// PLIRON: operation attribute accessors backed by `Context::op_attr_pool`.
    #[inline]
    pub fn attr_len(&self) -> usize {
        self.attrs.len as usize
    }

    #[inline]
    pub fn attr_is_empty(&self) -> bool {
        self.attrs.len == 0
    }

    #[inline]
    pub fn attr_get_id(&self, ctx: &Context, k: &crate::identifier::Identifier) -> Option<crate::attribute::AttrInstId> {
        if self.attrs.len == 0 {
            return None;
        }
        let kid = ctx.attr_key_id(k)?;
        let pool = ctx.op_attr_pool.borrow();
        pool[self.attrs.range()]
            .iter()
            .find_map(|&(id, v)| (id == kid).then_some(v))
    }

    #[inline]
    pub fn attr_get_obj<'c>(
        &self,
        ctx: &'c Context,
        k: &crate::identifier::Identifier,
    ) -> Option<&'c crate::attribute::AttrObj> {
        self.attr_get_id(ctx, k)
            .map(|id| crate::attribute::attr_get(ctx, id))
    }

    #[inline]
    pub fn attr_get<'c, T: crate::attribute::Attribute>(
        &self,
        ctx: &'c Context,
        k: &crate::identifier::Identifier,
    ) -> Option<&'c T> {
        self.attr_get_obj(ctx, k)
            .and_then(|ao| ao.downcast_ref::<T>())
    }

    pub fn attr_get_as<'c, T: ?Sized + crate::attribute::AttrInterfaceMarker + 'static>(
        &self,
        ctx: &'c Context,
        k: &crate::identifier::Identifier,
    ) -> Option<&'c T> {
        let id = self.attr_get_id(ctx, k)?;
        if !crate::attribute::attr_impls_id::<T>(ctx, id) {
            return None;
        }
        crate::attribute::attr_cast::<T>(&**crate::attribute::attr_get(ctx, id))
    }

    pub fn attr_impls<T: ?Sized + crate::attribute::AttrInterfaceMarker + 'static>(
        &self,
        ctx: &Context,
        k: &crate::identifier::Identifier,
    ) -> bool {
        self.attr_get_id(ctx, k)
            .is_some_and(|id| crate::attribute::attr_impls_id::<T>(ctx, id))
    }

    pub fn attr_set_id(
        &mut self,
        ctx: &Context,
        k: crate::identifier::Identifier,
        val: crate::attribute::AttrInstId,
    ) {
        let kid = ctx.intern_attr_key(&k);
        let mut pool = ctx.op_attr_pool.borrow_mut();
        let range = self.attrs.range();
        if let Some(slot) = pool[range.clone()].iter_mut().find(|(id, _)| *id == kid) {
            slot.1 = val;
            return;
        }
        // Append in place when this op owns the pool tail (common during IR build).
        if self.attrs.len == 0 {
            let off = pool.len() as u32;
            pool.push((kid, val));
            self.attrs = OpSpan { off, len: 1 };
        } else if range.end == pool.len() {
            pool.push((kid, val));
            self.attrs.len += 1;
        } else {
            let new_off = pool.len() as u32;
            let len = self.attrs.len;
            pool.reserve(len as usize + 1);
            for i in range {
                let entry = pool[i];
                pool.push(entry);
            }
            pool.push((kid, val));
            self.attrs = OpSpan {
                off: new_off,
                len: len + 1,
            };
        }
    }

    pub fn attr_set<T: crate::attribute::Attribute>(
        &mut self,
        ctx: &Context,
        k: crate::identifier::Identifier,
        v: T,
    ) {
        if crate::attribute::attr_stats_on() {
            crate::attribute::ATTR_STATS_SET.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            crate::attribute::attr_stats_key(&k, v.get_attr_id());
        }
        let id = crate::attribute::intern_attr(ctx, v);
        self.attr_set_id(ctx, k, id);
    }

    pub fn attr_set_obj(
        &mut self,
        ctx: &Context,
        k: crate::identifier::Identifier,
        v: crate::attribute::AttrObj,
    ) {
        let id = crate::attribute::attr_intern(ctx, v);
        self.attr_set_id(ctx, k, id);
    }

    pub fn attr_remove(
        &mut self,
        ctx: &Context,
        k: &crate::identifier::Identifier,
    ) -> Option<crate::attribute::AttrInstId> {
        if self.attrs.len == 0 {
            return None;
        }
        let kid = ctx.attr_key_id(k)?;
        let mut pool = ctx.op_attr_pool.borrow_mut();
        let range = self.attrs.range();
        let rel = pool[range.clone()].iter().position(|&(id, _)| id == kid)?;
        let idx = range.start + rel;
        let last = range.end - 1;
        let removed = pool[idx].1;
        pool.swap(idx, last);
        self.attrs.len -= 1;
        Some(removed)
    }

    pub fn attr_dict(&self, ctx: &Context) -> AttributeDict {
        if self.attrs.len == 0 {
            return AttributeDict::default();
        }
        let keys = ctx.attr_keys.borrow();
        let pool = ctx.op_attr_pool.borrow();
        let mut d = AttributeDict::default();
        for &(kid, val) in &pool[self.attrs.range()] {
            d.0.insert(keys[kid as usize].clone(), val);
        }
        d
    }

    pub fn attr_dict_skip_outlined(&self, ctx: &Context) -> AttributeDict {
        if self.attrs.len == 0 {
            return AttributeDict::default();
        }
        let keys = ctx.attr_keys.borrow();
        let pool = ctx.op_attr_pool.borrow();
        let mut d = AttributeDict::default();
        for &(kid, val) in &pool[self.attrs.range()] {
            if !crate::attribute::attr_should_outline_id(ctx, val) {
                d.0.insert(keys[kid as usize].clone(), val);
            }
        }
        d
    }

    pub fn set_attr_dict(&mut self, ctx: &Context, dict: &AttributeDict) {
        if dict.0.is_empty() {
            self.attrs = OpSpan::default();
            return;
        }
        let ids: alloc::vec::Vec<(u32, crate::attribute::AttrInstId)> = dict
            .0
            .iter()
            .map(|(k, &v)| (ctx.intern_attr_key(k), v))
            .collect();
        let mut pool = ctx.op_attr_pool.borrow_mut();
        let off = pool.len() as u32;
        let len = ids.len() as u32;
        pool.extend(ids);
        self.attrs = OpSpan { off, len };
    }

    pub fn attr_has_outlined(&self, ctx: &Context) -> bool {
        if self.attrs.len == 0 {
            return false;
        }
        let pool = ctx.op_attr_pool.borrow();
        pool[self.attrs.range()]
            .iter()
            .any(|&(_, val)| crate::attribute::attr_should_outline_id(ctx, val))
    }

    pub fn attr_any_key(&self, ctx: &Context, pred: impl Fn(&crate::identifier::Identifier) -> bool) -> bool {
        if self.attrs.len == 0 {
            return false;
        }
        let keys = ctx.attr_keys.borrow();
        let pool = ctx.op_attr_pool.borrow();
        pool[self.attrs.range()]
            .iter()
            .any(|&(kid, _)| pred(&keys[kid as usize]))
    }

    pub fn attr_find_key_str(
        &self,
        ctx: &Context,
        key_name: &str,
    ) -> Option<crate::attribute::AttrInstId> {
        if self.attrs.len == 0 {
            return None;
        }
        let keys = ctx.attr_keys.borrow();
        let pool = ctx.op_attr_pool.borrow();
        pool[self.attrs.range()]
            .iter()
            .find_map(|&(kid, val)| (keys[kid as usize].as_ref() == key_name).then_some(val))
    }

    /// PLIRON: raw result-node slice borrowed from the context pool
    /// (crate-internal read hatch).
    #[inline]
    pub(crate) fn results_slice<'a>(
        &self,
        ctx: &'a Context,
    ) -> core::cell::Ref<'a, [OpResult]> {
        core::cell::Ref::map(ctx.op_result_pool.borrow(), |pool| {
            &pool[self.results.range()]
        })
    }

    /// PLIRON: mutable result-node slice borrowed from the context
    /// pool (crate-internal write hatch).
    #[inline]
    pub(crate) fn results_slice_mut<'a>(
        &self,
        ctx: &'a Context,
    ) -> core::cell::RefMut<'a, [OpResult]> {
        core::cell::RefMut::map(ctx.op_result_pool.borrow_mut(), |pool| {
            &mut pool[self.results.range()]
        })
    }

    /// PLIRON: raw operand-node slice borrowed from the context pool
    /// (crate-internal read hatch).
    #[inline]
    pub(crate) fn operands_slice<'a>(
        &self,
        ctx: &'a Context,
    ) -> core::cell::Ref<'a, [Operand<Value>]> {
        core::cell::Ref::map(ctx.op_operand_pool.borrow(), |pool| {
            &pool[self.operands.range()]
        })
    }

    /// PLIRON: collect this op's operand defs.
    fn operand_defs(&self, ctx: &Context) -> Vec<Value> {
        self.operands_slice(ctx)
            .iter()
            .map(Operand::get_def)
            .collect()
    }

    /// PLIRON: append this op's operand defs to `out`, reusing the
    /// caller's allocation — [`Self::operands`] allocs fresh per call,
    /// which dominates in per-op lowering loops.
    pub fn operand_defs_into(&self, ctx: &Context, out: &mut Vec<Value>) {
        out.extend(self.operands_slice(ctx).iter().map(Operand::get_def));
    }

    /// PLIRON: drop every use held in `ptr`'s operand span and reset it
    /// to empty (orphaning the pool slots).
    fn drop_operand_uses(ptr: Ptr<Self>, ctx: &Context) {
        let span = ptr.deref(ctx).operands;
        {
            let pool = ctx.op_operand_pool.borrow();
            let mut links = ctx.use_links.borrow_mut();
            for opd in &pool[span.range()] {
                opd.drop_use(ctx, ptr, &mut links);
            }
        }
        ptr.deref_mut(ctx).operands = OpSpan::default();
    }

    /// PLIRON: rebuild `ptr`'s operand list from `defs`: unlinks every
    /// current operand use and writes fresh operand nodes into a new
    /// pool span. Existing `Use`s are invalidated (documented
    /// behaviour of operand mutation).
    fn rewrite_operands(ptr: Ptr<Self>, ctx: &Context, defs: impl AsRef<[Value]>) {
        let defs = defs.as_ref();
        let has_old = ptr.deref(ctx).operands.len != 0;
        if defs.is_empty() && !has_old {
            return;
        }
        // PLIRON: an op with no operands (a fresh clone shell) has no uses
        // to drop.
        if has_old {
            Self::drop_operand_uses(ptr, ctx);
        }
        let span = {
            let mut pool = ctx.op_operand_pool.borrow_mut();
            let mut links = ctx.use_links.borrow_mut();
            pool.reserve(defs.len());
            let off = pool.len() as u32;
            for &def in defs {
                pool.push(Operand::new(ctx, def, ptr, &mut links));
            }
            OpSpan {
                off,
                len: pool.len() as u32 - off,
            }
        };
        ptr.deref_mut(ctx).operands = span;
    }

    /// PLIRON: rebuild `ptr`'s result list into a fresh tail span of
    /// `new_len` OpResults seeded with `seed_ty`, moving each old node
    /// `i` to `map_old(i)` (`None` drops it). Identity (val_uid,
    /// def-node) of every moved result is preserved without Clone;
    /// unmapped nodes die with the orphaned span — the same silent
    /// drop semantics the SmallVec `remove` had.
    fn rewrite_results(
        ptr: Ptr<Self>,
        ctx: &Context,
        new_len: usize,
        seed_ty: TypeHandle,
        map_old: impl Fn(usize) -> Option<usize>,
    ) {
        let span = ptr.deref(ctx).results;
        let old = span.range();
        let seeds: Vec<OpResult> = (0..new_len)
            .map(|_| OpResult::new(ctx, seed_ty))
            .collect();
        {
            let mut pool = ctx.op_result_pool.borrow_mut();
            let new_off = pool.len();
            pool.extend(seeds);
            for i in (0..span.len as usize).rev() {
                if let Some(dst) = map_old(i) {
                    pool.swap(old.start + i, new_off + dst);
                }
            }
            ptr.deref_mut(ctx).results = OpSpan {
                off: new_off as u32,
                len: new_len as u32,
            };
        }
    }

    /// PLIRON: raw successor-node slice borrowed from the context pool
    /// (crate-internal read hatch).
    #[inline]
    pub(crate) fn successors_slice<'a>(
        &self,
        ctx: &'a Context,
    ) -> core::cell::Ref<'a, [Operand<Ptr<BasicBlock>>]> {
        core::cell::Ref::map(ctx.op_successor_pool.borrow(), |pool| {
            &pool[self.successors.range()]
        })
    }

    /// PLIRON: collect this op's successor defs.
    fn successor_defs(&self, ctx: &Context) -> Vec<Ptr<BasicBlock>> {
        self.successors_slice(ctx)
            .iter()
            .map(|opd| opd.get_def())
            .collect()
    }

    /// PLIRON: append this op's successor defs to `out`, reusing the
    /// caller's allocation — [`Self::successors`] allocs fresh per call.
    pub fn successor_defs_into(&self, ctx: &Context, out: &mut Vec<Ptr<BasicBlock>>) {
        out.extend(self.successors_slice(ctx).iter().map(|o| o.get_def()));
    }

    /// PLIRON: drop every use held in `ptr`'s successor span and reset
    /// the span to empty (orphaning the pool slots).
    fn drop_successor_uses(ptr: Ptr<Self>, ctx: &Context) {
        let span = ptr.deref(ctx).successors;
        {
            let pool = ctx.op_successor_pool.borrow();
            let mut links = ctx.use_links.borrow_mut();
            for succ in &pool[span.range()] {
                succ.drop_use(ctx, ptr, &mut links);
            }
        }
        ptr.deref_mut(ctx).successors = OpSpan::default();
    }

    /// PLIRON: rebuild `ptr`'s successor list from `defs`: unlinks every
    /// current successor use and writes fresh operand nodes into a new
    /// pool span. Existing `Use`s are invalidated (documented behaviour
    /// of successor mutation).
    fn rewrite_successors(ptr: Ptr<Self>, ctx: &Context, defs: Vec<Ptr<BasicBlock>>) {
        Self::drop_successor_uses(ptr, ctx);
        let span = {
            let mut pool = ctx.op_successor_pool.borrow_mut();
            let mut links = ctx.use_links.borrow_mut();
            pool.reserve(defs.len());
            let off = pool.len() as u32;
            for def in defs.into_iter() {
                pool.push(Operand::new(ctx, def, ptr, &mut links));
            }
            OpSpan {
                off,
                len: pool.len() as u32 - off,
            }
        };
        ptr.deref_mut(ctx).successors = span;
    }

    /// Get parent block.
    pub fn get_parent_block(&self) -> Option<Ptr<BasicBlock>> {
        self.block_links.parent_block
    }

    /// Get parent region.
    pub fn get_parent_region(&self, ctx: &Context) -> Option<Ptr<Region>> {
        self.get_parent_block()
            .and_then(|block| block.deref(ctx).get_parent_region())
    }

    /// Get parent operation.
    pub fn get_parent_op(&self, ctx: &Context) -> Option<Ptr<Operation>> {
        self.get_parent_block()
            .and_then(|block| block.deref(ctx).get_parent_op(ctx))
    }

    /// Number of results this operation has.
    pub fn get_num_results(&self) -> usize {
        self.results.len as usize
    }

    /// Get idx'th result as a Value. Panics on invalid index.
    pub fn get_result(&self, ctx: &Context, idx: usize) -> Value {
        self.results_slice(ctx)[idx].as_value(self.self_ptr)
    }

    /// Get an iterator over the results of this operation.
    pub fn results<'a>(&self, ctx: &'a Context) -> impl Iterator<Item = Value> + Clone + 'a {
        PoolIter::<ResVal, Ptr<Operation>>::new(ctx, self.self_ptr, self.results)
    }

    /// Add a result to the end of the result list, returning its index.
    pub fn push_result(this: Ptr<Self>, ctx: &Context, ty: TypeHandle) -> usize {
        let len = this.deref(ctx).get_num_results();
        Self::rewrite_results(this, ctx, len + 1, ty, |i| Some(i));
        len
    }

    /// Remove the last result. Panics if there are no results or if the result has uses.
    /// Any [Value] referring to the removed result is invalidated.
    pub fn pop_result(this: Ptr<Self>, ctx: &Context) {
        let len = this.deref(ctx).get_num_results();
        assert!(
            len > 0,
            "Can't pop result from operation {} with no results",
            OpDbg { op: this, ctx }
        );
        Self::remove_result(this, ctx, len - 1);
    }

    /// Insert a new result at `res_idx`, shifting existing results, from `res_idx`, to the right.
    /// Panics on invalid index.
    pub fn insert_result(this: Ptr<Self>, ctx: &Context, res_idx: usize, ty: TypeHandle) {
        let len = this.deref(ctx).get_num_results();
        Self::rewrite_results(this, ctx, len + 1, ty, |i| {
            Some(if i < res_idx { i } else { i + 1 })
        });
        given_names::insert_operation_result_name(ctx, this, res_idx, None);
    }

    /// Remove the result at `res_idx`, shifting existing results, from `res_idx + 1`, to the left.
    /// Panics on invalid index or if the removed result has uses.
    /// Any [Value] referring to the removed result is invalidated.
    pub fn remove_result(this: Ptr<Self>, ctx: &Context, res_idx: usize) {
        let value = this.deref(ctx).get_result(ctx, res_idx);
        assert!(
            !value.is_used(ctx),
            "Can't remove result {} from op {} with uses",
            res_idx,
            OpDbg { op: this, ctx }
        );
        given_names::remove_operation_result_name(ctx, this, res_idx);
        let seed_ty = this.deref(ctx).results_slice(ctx)[res_idx].ty;
        let len = this.deref(ctx).get_num_results();
        Self::rewrite_results(this, ctx, len - 1, seed_ty, |i| {
            if i == res_idx {
                None
            } else {
                Some(i - (i > res_idx) as usize)
            }
        });
    }

    /// Does any result of this operation have a use?
    pub fn has_use(&self, ctx: &Context) -> bool {
        self.results_slice(ctx).iter().any(|res| res.def.is_used())
    }

    /// Total number of uses (across all results).
    pub fn num_uses(&self, ctx: &Context) -> usize {
        self.results_slice(ctx)
            .iter()
            .fold(0, |count, res| count + res.def.num_uses())
    }

    ///  Get all uses of all results of this operation.
    pub fn uses<'a>(&self, ctx: &'a Context) -> impl Iterator<Item = Use<Value>> + 'a {
        self.results_slice(ctx)
            .iter()
            .flat_map(|res| res.def.uses(ctx))
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Get a reference to this operation's [Location].
    pub fn loc(&self) -> &Location {
        self.loc.as_ref()
    }

    /// PLIRON: owned copy of this operation's [Location] without promoting an inline `Dbg`.
    #[inline]
    pub fn loc_owned(&self) -> Location {
        self.loc.to_loc()
    }

    /// Set this operation's [Location].
    pub fn set_loc(&mut self, loc: Location) {
        self.loc = CompactLoc::from_loc(loc);
    }

    /// Get type of the idx'th result. Panics on invalid index.
    pub fn get_type(&self, ctx: &Context, idx: usize) -> TypeHandle {
        self.results_slice(ctx)[idx].ty
    }

    /// Get an iterator over the result types of this operation.
    pub fn result_types<'a>(
        &self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = TypeHandle> + Clone + 'a {
        PoolIter::<ResTy, Ptr<Operation>>::new(ctx, self.self_ptr, self.results)
    }

    /// Get an iterator over the operand types of this operation.
    pub fn operand_types<'a>(
        &'a self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = TypeHandle> + Clone {
        PoolIter::<OpdTy, Ptr<Operation>>::new(ctx, self.self_ptr, self.operands)
    }

    /// Get number of operands.
    pub fn get_num_operands(&self) -> usize {
        self.operands.len as usize
    }

    /// Get opd_idx'th operand of this [Operation]. Panics on invalid index.
    pub fn get_operand(&self, ctx: &Context, opd_idx: usize) -> Value {
        self.operands_slice(ctx)[opd_idx].get_def()
    }

    /// Get opd_idx'th operand as a [`Use<Value>`]. Panics on invalid index.
    pub fn get_operand_as_use(&self, ctx: &Context, opd_idx: usize) -> Use<Value> {
        self.operands_slice(ctx)[opd_idx].as_use(self.self_ptr)
    }

    /// Get an iterator over the operands of this operation.
    pub fn operands<'a>(&self, ctx: &'a Context) -> impl Iterator<Item = Value> + Clone + 'a {
        PoolIter::<OpdVal, Ptr<Operation>>::new(ctx, self.self_ptr, self.operands)
    }

    /// Get an iterator over the operands of this operation as [`Use<Value>`]s.
    pub fn operands_as_uses<'a>(
        &self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = Use<Value>> + 'a {
        PoolIter::<OpdUse, Ptr<Operation>>::new(ctx, self.self_ptr, self.operands)
    }

    /// PLIRON: replace the whole operand list in one rewrite. Pushing `defs`
    /// one at a time via [`Operation::push_operand`] pays a span realloc plus
    /// a full use-node rebuild per element; bulk construction (op cloning)
    /// does a single drop + span append.
    pub fn set_operands(this: Ptr<Operation>, ctx: &Context, defs: impl AsRef<[Value]>) {
        Self::rewrite_operands(this, ctx, defs);
    }

    /// Add a new operand to the end of the operand list, returning its index.
    pub fn push_operand(this: Ptr<Operation>, ctx: &Context, new_opd: Value) -> usize {
        let mut defs = this.deref(ctx).operand_defs(ctx);
        defs.push(new_opd);
        let idx = defs.len() - 1;
        Self::rewrite_operands(this, ctx, defs);
        idx
    }

    /// Remove the last operand. Panics if there are no operands.
    /// Any [`Use<Value>`](Use) of the removed operand is invalidated.
    /// The removed [Value] is returned for convenience.
    pub fn pop_operand(this: Ptr<Operation>, ctx: &Context) -> Value {
        let len = this.deref(ctx).get_num_operands();
        assert!(
            len > 0,
            "Can't pop operand from operation {} with no operands",
            OpDbg { op: this, ctx }
        );
        Self::remove_operand(this, ctx, len - 1)
    }

    /// Replace opd_idx'th operand of `this` with `other`. Panics on invalid index.
    /// Any [`Use<Value>`](Use) of the replaced operand will be invalidated.
    pub fn replace_operand(this: Ptr<Operation>, ctx: &Context, opd_idx: usize, other: Value) {
        let mut links = ctx.use_links.borrow_mut();
        let new_operand = Operand::new(ctx, other, this, &mut links);
        let span = this.deref(ctx).operands;
        let old = {
            let mut pool = ctx.op_operand_pool.borrow_mut();
            core::mem::replace(&mut pool[span.range()][opd_idx], new_operand)
        };
        old.drop_use(ctx, this, &mut links);
    }

    /// Insert a new operand at `opd_idx`, shifting existing operands, from `opd_idx`,
    /// to the right. Panics on invalid index (i.e., `opd_idx` > number of operands).
    pub fn insert_operand(this: Ptr<Operation>, ctx: &Context, opd_idx: usize, new_opd: Value) {
        let mut defs = this.deref(ctx).operand_defs(ctx);
        defs.insert(opd_idx, new_opd);
        Self::rewrite_operands(this, ctx, defs);
    }

    /// Remove the operand at `opd_idx`, shifting existing operands, from `opd_idx + 1`,
    /// to the left. Panics on invalid index (i.e., `opd_idx` >= number of operands).
    /// Any [`Use<Value>`](Use) of the removed operand is invalidated.
    /// The removed [Value] is returned for convenience.
    pub fn remove_operand(this: Ptr<Operation>, ctx: &Context, opd_idx: usize) -> Value {
        let mut defs = this.deref(ctx).operand_defs(ctx);
        let removed_value = defs.remove(opd_idx);
        Self::rewrite_operands(this, ctx, defs);
        removed_value
    }

    /// Get number of successors
    pub fn get_num_successors(&self) -> usize {
        self.successors.len as usize
    }

    /// Get the opd_idx'th successor of this [Operation]. Panics on invalid index.
    pub fn get_successor(&self, ctx: &Context, succ_idx: usize) -> Ptr<BasicBlock> {
        self.successors_slice(ctx)[succ_idx].get_def()
    }

    /// Get the opd_idx'th successor as a [`Use<Ptr<BasicBlock>>`]. Panics on invalid index.
    pub fn get_successor_as_use(
        &self,
        ctx: &Context,
        succ_idx: usize,
    ) -> Use<Ptr<BasicBlock>> {
        self.successors_slice(ctx)[succ_idx].as_use(self.self_ptr)
    }

    /// Replace opd_idx'th successor of `this` with `other`. Panics on invalid index.
    /// Any [`Use<Ptr<BasicBlock>>`](Use) of the replaced successor will be invalidated.
    pub fn replace_successor(
        this: Ptr<Operation>,
        ctx: &Context,
        succ_idx: usize,
        other: Ptr<BasicBlock>,
    ) {
        let mut links = ctx.use_links.borrow_mut();
        let new_successor = Operand::new(ctx, other, this, &mut links);
        let span = this.deref(ctx).successors;
        let old = {
            let mut pool = ctx.op_successor_pool.borrow_mut();
            core::mem::replace(&mut pool[span.range()][succ_idx], new_successor)
        };
        old.drop_use(ctx, this, &mut links);
    }

    /// Add a new successor to the end of the successor list, returning its index.
    pub fn push_successor(this: Ptr<Operation>, ctx: &Context, new_succ: Ptr<BasicBlock>) -> usize {
        let mut defs = this.deref(ctx).successor_defs(ctx);
        defs.push(new_succ);
        let idx = defs.len() - 1;
        Self::rewrite_successors(this, ctx, defs);
        idx
    }

    /// Remove the last successor. Panics if there are no successors.
    /// Any [`Use<Ptr<BasicBlock>>`](Use) of the removed successor is invalidated.
    /// The removed `Ptr<BasicBlock>` is returned for convenience.
    pub fn pop_successor(this: Ptr<Operation>, ctx: &Context) -> Ptr<BasicBlock> {
        let len = this.deref(ctx).get_num_successors();
        assert!(
            len > 0,
            "Can't pop successor from operation {} with no successors",
            OpDbg { op: this, ctx }
        );
        Self::remove_successor(this, ctx, len - 1)
    }

    /// Insert a new successor at `succ_idx`, shifting existing successors, from `succ_idx`,
    /// to the right. Panics on invalid index (i.e., `succ_idx` > number of successors).
    pub fn insert_successor(
        this: Ptr<Operation>,
        ctx: &Context,
        succ_idx: usize,
        new_succ: Ptr<BasicBlock>,
    ) {
        let mut defs = this.deref(ctx).successor_defs(ctx);
        defs.insert(succ_idx, new_succ);
        Self::rewrite_successors(this, ctx, defs);
    }

    /// Remove the successor at `succ_idx`, shifting existing successors, from `succ_idx + 1`,
    /// to the left. Panics on invalid index (i.e., `succ_idx` >= number of successors).
    /// Any [`Use<Ptr<BasicBlock>>`](Use) of the removed successor is invalidated.
    /// The removed `Ptr<BasicBlock>` is returned for convenience.
    pub fn remove_successor(
        this: Ptr<Operation>,
        ctx: &Context,
        succ_idx: usize,
    ) -> Ptr<BasicBlock> {
        let mut defs = this.deref(ctx).successor_defs(ctx);
        let removed_block = defs.remove(succ_idx);
        Self::rewrite_successors(this, ctx, defs);
        removed_block
    }

    /// Get an iterator on the successors.
    pub fn successors<'a>(
        &self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = Ptr<BasicBlock>> + Clone + 'a {
        PoolIter::<SuccBlk, Ptr<Operation>>::new(ctx, self.self_ptr, self.successors)
    }

    /// Get an iterator over the successors of this operation as [`Use<Ptr<BasicBlock>>`]s.
    pub fn successors_as_uses<'a>(
        &self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = Use<Ptr<BasicBlock>>> + 'a {
        PoolIter::<SuccUse, Ptr<Operation>>::new(ctx, self.self_ptr, self.successors)
    }

    /// PLIRON: `ptr`'s dispatch pair from the dense `ctx.op_kind`
    /// table — panics on a stale/dangling `Ptr` exactly as `deref`
    /// would (cleared tag at dealloc, version mismatch on reuse).
    #[inline]
    fn dispatch(ptr: Ptr<Self>, ctx: &Context) -> ConcreteOpInfo {
        let i = crate::linked_list::links_index(ptr);
        let Some(&tag) = ctx.op_kind_tags.get(i) else {
            panic!("Dangling Ptr deref");
        };
        if tag != ptr.idx.ffi() {
            panic!("Dangling Ptr deref");
        }
        let kid = ctx.op_kind_ids[i];
        ctx.op_kind_table[kid as usize]
    }

    /// Create an [OpObj] corresponding to self.
    /// [get_op](Self::get_op) is more efficient if the concrete type is known.
    pub fn get_op_dyn(ptr: Ptr<Self>, ctx: &Context) -> OpObj {
        (Self::dispatch(ptr, ctx).0)(ptr)
    }

    /// Creates the concrete [Op] corresponding to self.
    pub fn get_op<T: Op>(ptr: Ptr<Self>, ctx: &Context) -> Option<T> {
        Self::is_op::<T>(ptr, ctx).then_some(T::from_operation(ptr))
    }

    /// Is this operation an instance of the concrete [Op] `T`?
    pub fn is_op<T: Op>(ptr: Ptr<Self>, ctx: &Context) -> bool {
        Self::dispatch(ptr, ctx).1 == T::get_concrete_op_info().1
    }

    /// Get the [OpId] this Operation. Builds an intermediate [OpObj].
    pub fn get_opid(ptr: Ptr<Self>, ctx: &Context) -> OpId {
        Self::get_op_dyn(ptr, ctx).get_opid()
    }

    /// PLIRON: the concrete op's `TypeId` — the same discriminator
    /// [`Self::is_op`] uses, hoistable out of hot per-op dispatch
    /// chains (a `TypeId` compare beats an `OpId` string compare).
    #[inline]
    pub fn op_type_id(ptr: Ptr<Self>, ctx: &Context) -> core::any::TypeId {
        Self::dispatch(ptr, ctx).1
    }

    /// PLIRON: append `items` to the context-global region pool and
    /// return the span covering them (DoD step 5).
    pub(crate) fn alloc_region_span(
        ctx: &Context,
        items: impl IntoIterator<Item = Ptr<Region>>,
    ) -> OpSpan {
        let mut pool = ctx.op_region_pool.borrow_mut();
        let off = pool.len() as u32;
        pool.extend(items);
        OpSpan {
            off,
            len: pool.len() as u32 - off,
        }
    }

    /// PLIRON: allocate an `Operation` and record `concrete_op` in
    /// `ctx.op_kind` without storing a duplicate copy on the node.
    fn alloc_with_kid<T: FnOnce(Ptr<Self>) -> Self>(
        ctx: &mut Context,
        kid: u16,
        f: T,
    ) -> Ptr<Self> {
        let creator = |idx: crate::context::ArenaIndex| {
            let t = f(Ptr::<Self> {
                idx,
                _dummy: PhantomData::<Self>,
            });
            core::cell::RefCell::new(t)
        };
        let ptr = Ptr::<Self> {
            idx: Self::get_arena_mut(ctx).insert_with_key(creator),
            _dummy: PhantomData,
        };
        let i = crate::linked_list::links_index(ptr);
        let tags = &mut ctx.op_kind_tags;
        let ids = &mut ctx.op_kind_ids;
        if tags.len() <= i {
            tags.resize(i + 1, 0);
            ids.resize(i + 1, 0);
        }
        tags[i] = ptr.idx.ffi();
        ids[i] = kid;
        ptr
    }

    /// Get a [Ptr] to the `reg_idx`th region. Panics on invalid index.
    pub fn get_region(&self, ctx: &Context, reg_idx: usize) -> Ptr<Region> {
        assert!(
            reg_idx < self.num_regions(),
            "get_region({reg_idx}) on {} with {} region(s)",
            (Self::dispatch(self.self_ptr, ctx).0)(self.self_ptr).get_opid(),
            self.num_regions()
        );
        ctx.op_region_pool.borrow()[self.regions.off as usize + reg_idx]
    }

    /// Number of regions.
    pub fn num_regions(&self) -> usize {
        self.regions.len as usize
    }

    /// Add a new empty region to the operation and return its [Ptr].
    pub fn add_region(ptr: Ptr<Self>, ctx: &mut Context) -> Ptr<Region> {
        let region = Region::new(ctx, ptr);
        Self::push_region(ptr, ctx, region);
        region
    }

    /// PLIRON: append `region` to this op's region span — allocates a new
    /// pool span and orphans the old one.
    pub(crate) fn push_region(ptr: Ptr<Self>, ctx: &Context, region: Ptr<Region>) {
        let mut cur = ptr.deref(ctx).regions_slice(ctx).to_vec();
        cur.push(region);
        let span = Self::alloc_region_span(ctx, cur);
        ptr.deref_mut(ctx).regions = span;
    }

    /// PLIRON: remove `region` from this op's region span (swap_remove
    /// semantics: order is not preserved).
    pub(crate) fn remove_region_by_value(
        ptr: Ptr<Self>,
        ctx: &Context,
        region: Ptr<Region>,
    ) {
        let mut cur = ptr.deref(ctx).regions_slice(ctx).to_vec();
        let pos = cur
            .iter()
            .position(|x| *x == region)
            .expect("Region missing in it's current parent Operation");
        cur.swap_remove(pos);
        let span = Self::alloc_region_span(ctx, cur);
        ptr.deref_mut(ctx).regions = span;
    }

    /// Erase `reg_idx`'th region. Affects the index of all regions after it.
    /// Panics on invalid index.
    pub fn erase_region(ptr: Ptr<Self>, ctx: &mut Context, reg_idx: usize) {
        let reg = ptr.deref(ctx).get_region(ctx, reg_idx);
        Region::drop_all_uses(reg, ctx);
        let mut cur = ptr.deref(ctx).regions_slice(ctx).to_vec();
        cur.remove(reg_idx);
        let span = Self::alloc_region_span(ctx, cur);
        ptr.deref_mut(ctx).regions = span;
        ArenaObj::dealloc(reg, ctx);
    }

    /// Get an iterator on the regions.
    pub fn regions<'a>(
        &self,
        ctx: &'a Context,
    ) -> impl Iterator<Item = Ptr<Region>> + Clone + 'a {
        PoolIter::<RegPtr, Ptr<Operation>>::new(ctx, self.self_ptr, self.regions)
    }

    /// PLIRON: raw region-id slice borrowed from the context pool
    /// (crate-internal read hatch).
    #[inline]
    pub(crate) fn regions_slice<'a>(
        &self,
        ctx: &'a Context,
    ) -> core::cell::Ref<'a, [Ptr<Region>]> {
        core::cell::Ref::map(ctx.op_region_pool.borrow(), |pool| {
            &pool[self.regions.range()]
        })
    }

    /// Get [ConcreteOpInfo], useful for creating a [new](Operation::new) operation
    /// of the same kind.
    /// PLIRON: reads from `ctx.op_kind` so `Operation` does not duplicate it.
    pub fn concrete_op_info(&self, ctx: &Context) -> ConcreteOpInfo {
        Self::dispatch(self.self_ptr, ctx)
    }

    /// Get [ConcreteOpInfo] directly from `ptr` and `ctx`.
    #[inline]
    /// PLIRON: the interned op-kind id of `ptr` (for [`Operation::new_kid`]).
    pub(crate) fn kind_id_in(ptr: Ptr<Self>, ctx: &Context) -> u16 {
        let i = crate::linked_list::links_index(ptr);
        match ctx.op_kind_tags.get(i) {
            Some(&tag) if tag == ptr.idx.ffi() => ctx.op_kind_ids[i],
            _ => panic!("Dangling Ptr deref"),
        }
    }

    pub fn concrete_op_info_in(ptr: Ptr<Self>, ctx: &Context) -> ConcreteOpInfo {
        Self::dispatch(ptr, ctx)
    }

    /// Drop all uses that this operation holds.
    pub fn drop_all_uses(ptr: Ptr<Self>, ctx: &Context) {
        // The operands cease to be a use of their definitions.
        Self::drop_operand_uses(ptr, ctx);
        // The successors cease to be a use of their definitions.
        Self::drop_successor_uses(ptr, ctx);

        let regions = ptr.deref(ctx).regions_slice(ctx).to_vec();
        for region in regions {
            Region::drop_all_uses(region, ctx);
        }
    }

    /// Unlink and deallocate this operation and everything that it contains.
    /// Panics if there are any uses of this operation.
    pub fn erase(ptr: Ptr<Self>, ctx: &mut Context) {
        Self::drop_all_uses(ptr, ctx);
        assert!(
            !ptr.deref(ctx).has_use(ctx),
            "Operation {} with use in {} being erased",
            OpDbg { op: ptr, ctx },
            OpDbg {
                op: ptr.deref(ctx).uses(ctx).next().unwrap().user_op,
                ctx
            }
        );
        if ptr.is_linked(ctx) {
            ptr.unlink(ctx);
        }
        ArenaObj::dealloc(ptr, ctx);
    }

    /// Parse a top level operation from a [StateStream].
    /// Top level parser looks for outlined attributes.
    pub fn top_level_parse<'a>(
        state_stream: &mut parsable::StateStream<'a>,
    ) -> ParseResult<'a, Ptr<Self>> {
        Operation::parse(
            state_stream,
            OperationParserConfig {
                look_for_outlined_attrs: true,
            },
        )
    }

    /// A parser combinator to parse a top level operation.
    /// Top level parser looks for outlined attributes.
    pub fn top_level_parser<'a>()
    -> impl Parser<StateStream<'a>, Output = Ptr<Self>, PartialState = ()> + 'a {
        combine::parser(move |parsable_state: &mut StateStream<'a>| {
            Self::top_level_parse(parsable_state)
        })
    }
}

impl ArenaObj for Operation {
    fn get_arena(ctx: &Context) -> &Arena<Self> {
        &ctx.operations
    }
    fn get_arena_mut(ctx: &mut Context) -> &mut Arena<Self> {
        &mut ctx.operations
    }
    /// PLIRON: unused for `Operation`; call [`Operation::alloc_with_kid`]
    /// so `ctx.op_kind` is always populated.
    fn alloc<T: FnOnce(Ptr<Self>) -> Self>(_ctx: &mut Context, _f: T) -> Ptr<Self> {
        unreachable!("Operation must be allocated via Operation::alloc_with_kid")
    }
    /// PLIRON: clears the `op_kind` entry on top of the default
    /// dealloc, so a stale `Ptr` hits a cleared tag.
    fn dealloc(ptr: Ptr<Self>, ctx: &mut Context) {
        Self::dealloc_sub_objects(ptr, ctx);
        Self::get_arena_mut(ctx).remove(ptr.idx);
        if let Some(tag) = ctx
            .op_kind_tags
            .get_mut(crate::linked_list::links_index(ptr))
        {
            *tag = 0;
        }
    }
    fn dealloc_sub_objects(ptr: Ptr<Self>, ctx: &mut Context) {
        let regions = ptr.deref(ctx).regions_slice(ctx).to_vec();
        for region in regions {
            ArenaObj::dealloc(region, ctx);
        }
    }
    fn get_self_ptr(&self, _ctx: &Context) -> Ptr<Self> {
        self.self_ptr
    }
}

/// Container for a [Use] in an [Operation].
pub(crate) struct Operand<T: DefUseParticipant> {
    pub(crate) r#use: UseNode<T>,
    pub(crate) use_uid: u64,
}

impl<T: DefUseParticipant + DefTrait> Operand<T> {
    /// Get the definition of this use.
    fn get_def(&self) -> T {
        self.r#use.get_def()
    }

    /// Drop this use, removing self from its definition's uses list.
    /// PLIRON: `links` is the caller's `use_links` borrow — span walks
    /// drop many operands under one borrow.
    fn drop_use(&self, ctx: &Context, op: Ptr<Operation>, links: &mut UseLinks) {
        self.get_def().get_defnode_mut(ctx).remove_use(
            links,
            &Use {
                user_op: op,
                use_uid: self.use_uid,
                _dummy: PhantomData,
            },
        );
    }

    /// Create a new Operand in `user_op`.
    /// PLIRON: `links` is the caller's `use_links` borrow — span
    /// construction creates many operands under one borrow.
    fn new(
        ctx: &Context,
        def: T,
        user_op: Ptr<Operation>,
        links: &mut UseLinks,
    ) -> Operand<T> {
        // PLIRON: the use's uid is minted by the intrusive use list —
        // (slot_gen << 32) | slot_index, see [crate::value::UseLinks].
        let (unode, use_uid) = def.get_defnode_mut(ctx).add_use(links, def, user_op);
        Operand {
            r#use: unode,
            use_uid,
        }
    }

    /// Verify that self is a valid operand of `user_op`.
    fn verify(&self, ctx: &Context, user_op: Ptr<Operation>) -> Result<()> {
        let def = self.get_def();
        let r#use = Use {
            user_op,
            use_uid: self.use_uid,
            _dummy: PhantomData,
        };
        if !def.get_defnode_ref(ctx).has_use_of(ctx, &r#use) {
            verify_err!(
                user_op.deref(ctx).loc(),
                DefUseVerifyErr::OperandNotUseOfDef
            )
        } else {
            Ok(())
        }
    }

    /// Build a [Use] corresponding to this operand.
    fn as_use(&self, user_op: Ptr<Operation>) -> Use<T> {
        Use {
            user_op,
            use_uid: self.use_uid,
            _dummy: PhantomData,
        }
    }
}

impl<T: DefUseParticipant + Named> Printable for Operand<T> {
    fn fmt(
        &self,
        ctx: &Context,
        _state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        write!(f, "{}", self.r#use.get_def().unique_name(ctx))
    }
}

impl<T: DefUseParticipant + Typed> Typed for Operand<T> {
    fn get_type(&self, ctx: &Context) -> TypeHandle {
        self.r#use.get_def().get_type(ctx)
    }
}

#[derive(Error, Debug)]

pub enum DefUseVerifyErr {
    #[error("Operand is not a use of its def")]
    OperandNotUseOfDef,
    #[error("Use of {0} not dominated by definition")]
    UseNotDominatedByDef(Identifier),
}

/// Verify that every value in the IR dominates all of its uses.
pub fn verify_value_dominance(ir: Ptr<Operation>, ctx: &Context) -> Result<()> {
    let dom_info = &mut DomInfo::default();

    fn check_value_use(
        ctx: &Context,
        dom_info: &mut DomInfo,
        value: Value,
    ) -> WalkResult<pliron::result::Error> {
        for r#use in value.uses_iter(ctx) {
            let user_op = r#use.user_op();
            if !dom_info.value_strictly_dominates_op(ctx, value, user_op) {
                return walk_break(verify_error!(
                    user_op.deref(ctx).loc(),
                    DefUseVerifyErr::UseNotDominatedByDef(value.unique_name(ctx))
                ));
            }
        }
        walk_advance()
    }

    let walker = graph::walkers::interruptible::immutable::walk_op;
    fn walker_callback(
        ctx: &Context,
        dom_info: &mut DomInfo,
        ir_node: IRNode,
    ) -> WalkResult<pliron::result::Error> {
        match ir_node {
            IRNode::Operation(opr) => {
                let results: Vec<_> = opr.deref(ctx).results(ctx).collect();
                for result in results {
                    check_value_use(ctx, dom_info, result)?;
                }
                walk_advance()
            }
            IRNode::BasicBlock(block) => {
                let args: Vec<_> = block.deref(ctx).arguments(ctx).collect();
                for arg in args {
                    check_value_use(ctx, dom_info, arg)?;
                }
                walk_advance()
            }
            IRNode::Region(_region) => walk_advance(),
        }
    }
    match walker(
        ctx,
        dom_info,
        &WALKCONFIG_PREORDER_FORWARD,
        ir,
        walker_callback,
    ) {
        core::ops::ControlFlow::Continue(_) => {}
        core::ops::ControlFlow::Break(err) => return Err(err),
    }
    Ok(())
}

/// Verify an operation and all its nested regions and blocks.
pub fn verify_operation(opr: Ptr<Operation>, ctx: &Context) -> Result<()> {
    // Verify attributes, operand, successors, region, results, interfaces and the Op's verifier.
    opr.deref(ctx).verify(ctx)?;
    // Verify that every definition in the IR rooted at opr, dominates its uses.
    verify_value_dominance(opr, ctx)
}

impl Verify for Operation {
    fn verify(&self, ctx: &Context) -> Result<()> {
        fn verify_inner(opr: &Operation, ctx: &Context) -> Result<()> {
            opr.attr_dict_skip_outlined(ctx)
                .iter(ctx)
                .try_for_each(|(_, attr)| verify_attr(&**attr, ctx))?;
            opr.operands_slice(ctx)
                .iter()
                .try_for_each(|opd| opd.verify(ctx, opr.self_ptr))?;
            opr.successors_slice(ctx)
                .iter()
                .try_for_each(|succ| succ.verify(ctx, opr.self_ptr))?;
            opr.regions_slice(ctx)
                .iter()
                .try_for_each(|region| region.verify(ctx))?;
            opr.results_slice(ctx)
                .iter()
                .try_for_each(|res| res.as_value(opr.self_ptr).verify(ctx))?;
            let op = &*Operation::get_op_dyn(opr.self_ptr, ctx);
            if op_impls::<dyn IsTerminatorInterface>(op)
                && opr.self_ptr.get_next(ctx).is_some()
            {
                let loc = opr.loc.to_loc();
                let parent_block = opr
                    .get_parent_block()
                    .expect("There's a next operation, so there must be a parent block");
                verify_err!(
                    loc,
                    BasicBlockVerifyErr::TerminatorNotLast(
                        parent_block.unique_name(ctx).disp(ctx).to_string()
                    )
                )?
            }
            op.verify_interfaces(ctx)?;
            op.verify(ctx)
        }
        verify_inner(self, ctx).inspect_err(|err| {
            log::error!(target: "verify_error","{} in operation:\n{}", err.disp(ctx),
                    OpDbg { op: self.self_ptr, ctx })
        })
    }
}

impl Printable for Operation {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        Self::get_op_dyn(self.self_ptr, ctx).fmt(ctx, state, f)?;
        outlined::preprint_outline_operation(ctx, self.self_ptr, state.share(), f)?;

        if self.get_parent_op(ctx).is_none() {
            outlined::print_outlines(ctx, state.share(), f)?;
        }

        Ok(())
    }
}


/// Configuration for the [Operation] parser.
#[derive(Clone)]
pub struct OperationParserConfig {
    /// If set, the parser will look for outlined attributes after parsing the operation.
    pub look_for_outlined_attrs: bool,
}

impl Parsable for Operation {
    type Arg = OperationParserConfig;
    type Parsed = Ptr<Operation>;

    // Look for either of
    // - res_1, res_2, ..., res_n = opid
    // - opid
    // and hand it over to the Op specific parser.
    fn parse<'a>(
        state_stream: &mut parsable::StateStream<'a>,
        arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed> {
        let loc = state_stream.loc();
        let _src = loc
            .source()
            .expect("Location from Parsable must be Location::SrcPos");

        let results_opid = spaces()
            .with(combine::optional(attempt(
                list_parser(',', (location(), Identifier::parser(()))).skip(spaced(token('='))),
            )))
            .and(spaced(OpId::parser(())));

        results_opid
            .then(|(results_opt, opid)| {
                let loc = loc.clone();
                let results: Vec<_> = results_opt
                    .unwrap_or(vec![])
                    .into_iter()
                    .map(|(res_loc, id)| (id, (res_loc)))
                    .collect();
                combine::parser(move |parsable_state: &mut StateStream<'a>| {
                    let state = &parsable_state.state;
                    let dialect = state
                        .ctx
                        .dialects
                        .get(&opid.dialect)
                        .expect("Dialect name parsed but dialect isn't registered");
                    let Some(opid_parser) = dialect.ops.get(&opid) else {
                        input_err!(loc.clone(), "Unregistered Op {}", opid.disp(state.ctx))?
                    };
                    let op = opid_parser(parsable_state, results.clone())
                        .map(|(op, c)| (op.get_operation(), c));

                    if let Ok((op, _)) = op {
                        // Set the location of the operation to be from where we just parsed it.
                        // If it has a different one specified as part of its outlined information,
                        // that will be overwritten with later.
                        op.deref_mut(parsable_state.state.ctx).set_loc(loc.clone());
                        // If there's an outline index, post-parse it.
                        postparse_outline(parsable_state, op)?;
                    }

                    if arg.look_for_outlined_attrs {
                        // If we are looking for outlined attributes, parse them now.
                        parse_outlines(parsable_state)?;
                    }

                    op
                })
            })
            .parse_stream(state_stream)
            .into()
    }
}

/// Print an [Operation] using its normal printer with all regions elided.
pub fn print_dbg(
    ctx: &Context,
    opr: Ptr<Operation>,
    f: &mut core::fmt::Formatter<'_>,
) -> core::fmt::Result {
    let state = printable::State::default();
    state.set_region_print_depth_limit(printable::RegionPrintDepthLimit::Max(0));
    // `Operation::printable` prints outlined attributes, which we don't want here.
    // So call the `Op` printer directly
    Operation::get_op_dyn(opr, ctx).fmt(ctx, &state, f)
}

/// A helper type that implements [Display](core::fmt::Display) and [Debug](core::fmt::Debug)
/// for debug printing an [Operation] with [print_dbg].
pub struct OpDbg<'a> {
    pub op: Ptr<Operation>,
    pub ctx: &'a Context,
}

impl<'a> core::fmt::Display for OpDbg<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        print_dbg(self.ctx, self.op, f)
    }
}

impl<'a> core::fmt::Debug for OpDbg<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        print_dbg(self.ctx, self.op, f)
    }
}
