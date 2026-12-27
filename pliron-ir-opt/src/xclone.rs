//! Cross-context body replication (`PLIRON_XCGU_SHARE`): clone a function
//! body from one pliron `Context` (the xcgu template) into another,
//! re-interning every type and attribute handle. Within-context cloning
//! (`clone_blocks_into`) copies handles verbatim; here nothing is valid
//! across the context boundary except plain data, so the copier remaps:
//!
//! - `TypeHandle`s — per-kind downcast reconstruction in the destination
//!   (`remap_type`), memoized per replication. Named structs remap by
//!   name (opaque shell first, then body) so recursive types terminate.
//! - `AttrInstId`s / nested `AttrObj`s — leaf attributes clone verbatim;
//!   the container (`builtin.vec`/`builtin.dict`) and type-embedding
//!   (`builtin.type`, `llvm.zero`/`undef`/`poison`) kinds remap their
//!   contents. Unknown kinds are a coverage bailout (`Unsupported`), never
//!   a silent copy: an unremapped handle would resolve to a different
//!   object in the destination.
//!
//! The clone is a full independent copy — no sharing with the template
//! remains, so downstream per-CGU mutation is safe.

use pliron::attribute::{AttrInstId, AttrObj, AttributeDict, attr_get, attr_intern};
use pliron::basic_block::BasicBlock;
use pliron::builtin::attributes::{
    BoolAttr, DictAttr, FPBFloatAttr, FPDoubleAttr, FPHalfAttr, FPSingleAttr, GivenNamesAttr, IdentifierAttr,
    IntegerAttr, OperandSegmentSizesAttr, StringAttr, TypeAttr, UnitAttr, VecAttr,
};
use pliron::builtin::types::{BF16Type, FP16Type, FP32Type, FP64Type, FunctionType, IntegerType, UnitType};
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::{
    AddressSpaceAttr, AggregateAttr, AlignmentAttr, AtomicOrderingAttr, AtomicRmwKindAttr, BytesAttr,
    CaseValuesAttr, FCmpPredicateAttr, FastmathFlagsAttr, GepIndicesAttr, GepNoWrapFlagsAttr, ICmpPredicateAttr,
    InsertExtractValueIndicesAttr, IntegerOverflowFlagsAttr, LinkageAttr, PoisonAttr, ShuffleVectorMaskAttr,
    SplatAttr, SymbolAddrAttr, SyncScopeAttr, UndefAttr, ZeroAttr,
};
use pliron_llvm::types::{ArrayType, FuncType, PointerType, StructType, VectorType, VoidType};
use rustc_hash::FxHashMap;

/// Why a body cannot be replicated. Carries a static tag for the coverage
/// tallies; the string payload is for tracing.
#[derive(Debug)]
pub struct Unsupported(pub &'static str);

/// Per-replication state: the cross-context memos plus the entity mapping
/// the caller needs to mirror `State` side tables keyed by op/value.
pub struct XClone {
    pub tymap: FxHashMap<TypeHandle, TypeHandle>,
    amap: FxHashMap<AttrInstId, AttrInstId>,
    pub vmap: FxHashMap<Value, Value>,
    pub bmap: FxHashMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    pub omap: FxHashMap<Ptr<Operation>, Ptr<Operation>>,
}

impl XClone {
    pub fn new() -> Self {
        Self {
            tymap: FxHashMap::default(),
            amap: FxHashMap::default(),
            vmap: FxHashMap::default(),
            bmap: FxHashMap::default(),
            omap: FxHashMap::default(),
        }
    }

    /// Start another body into the same destination context, keeping the
    /// type/attr memos. Their entries are (source template handle ->
    /// destination handle) pairs; both contexts outlive the replication
    /// batch, so the memo stays valid and each distinct type/attr is
    /// re-interned once per destination CGU instead of once per body.
    /// The op/value/block maps are per-body and are cleared.
    pub fn reset_body(&mut self) {
        self.vmap.clear();
        self.bmap.clear();
        self.omap.clear();
    }

    /// Destination handle for source type `ty`, re-interning as needed.
    pub fn remap_type(&mut self, src: &Context, dst: &Context, ty: TypeHandle) -> Result<TypeHandle, Unsupported> {
        if let Some(&t) = self.tymap.get(&ty) {
            return Ok(t);
        }
        let out = self.remap_type_slow(src, dst, ty)?;
        self.tymap.insert(ty, out);
        Ok(out)
    }

    fn remap_type_slow(&mut self, src: &Context, dst: &Context, ty: TypeHandle) -> Result<TypeHandle, Unsupported> {
        let obj = ty.deref(src);
        macro_rules! leaf {
            ($t:ty, $get:expr) => {
                if let Some(concrete) = obj.downcast_ref::<$t>() {
                    let g = $get;
                    return Ok((g)(concrete, dst));
                }
            };
        }
        // Leaf types: no embedded handles, re-intern the same content.
        leaf!(IntegerType, |t: &IntegerType, dst: &Context| {
            IntegerType::get(dst, t.width(), t.signedness()).to_handle()
        });
        leaf!(FP32Type, |_t: &FP32Type, dst: &Context| FP32Type::get(dst).to_handle());
        leaf!(FP64Type, |_t: &FP64Type, dst: &Context| FP64Type::get(dst).to_handle());
        leaf!(FP16Type, |_t: &FP16Type, dst: &Context| FP16Type::get(dst).to_handle());
        leaf!(BF16Type, |_t: &BF16Type, dst: &Context| BF16Type::get(dst).to_handle());
        leaf!(UnitType, |_t: &UnitType, dst: &Context| UnitType::get(dst).to_handle());
        leaf!(VoidType, |_t: &VoidType, dst: &Context| VoidType::get(dst).to_handle());
        leaf!(PointerType, |t: &PointerType, dst: &Context| PointerType::get(dst, t.address_space())
            .to_handle());
        // Composite types: remap children first.
        if let Some(t) = obj.downcast_ref::<FunctionType>() {
            use pliron::builtin::type_interfaces::FunctionTypeInterface;
            let args = t
                .arg_types()
                .into_iter()
                .map(|a| self.remap_type(src, dst, a))
                .collect::<Result<Vec<_>, _>>()?;
            let results = t
                .res_types()
                .into_iter()
                .map(|a| self.remap_type(src, dst, a))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(FunctionType::get(dst, args, results).to_handle());
        }
        if let Some(t) = obj.downcast_ref::<FuncType>() {
            use pliron::builtin::type_interfaces::FunctionTypeInterface;
            let args = t
                .arg_types()
                .into_iter()
                .map(|a| self.remap_type(src, dst, a))
                .collect::<Result<Vec<_>, _>>()?;
            let res = self.remap_type(src, dst, t.result_type())?;
            return Ok(FuncType::get(dst, res, args, t.is_var_arg()).to_handle());
        }
        if let Some(t) = obj.downcast_ref::<ArrayType>() {
            let elem = self.remap_type(src, dst, t.elem_type())?;
            return Ok(ArrayType::get(dst, elem, t.size()).to_handle());
        }
        if let Some(t) = obj.downcast_ref::<VectorType>() {
            let elem = self.remap_type(src, dst, t.elem_type())?;
            return Ok(VectorType::get(dst, elem, t.num_elements(), t.kind()).to_handle());
        }
        if let Some(t) = obj.downcast_ref::<StructType>() {
            if let Some(name) = t.name() {
                // Named struct: uniqued by name, possibly recursive. Create
                // the destination shell (opaque) and memoize it before
                // remapping the body, so recursion through the name
                // terminates; then set the body.
                let shell = match StructType::get_named(dst, name.clone(), None) {
                    Ok(h) => h.to_handle(),
                    Err(_) => return Err(Unsupported("struct-named")),
                };
                self.tymap.insert(ty, shell);
                if !t.is_opaque() {
                    let layout = t.layout();
                    let fields = t
                        .fields()
                        .map(|f| self.remap_type(src, dst, f))
                        .collect::<Result<Vec<_>, _>>()?;
                    match StructType::get_named(dst, name.clone(), Some((fields, layout))) {
                        Ok(h) => return Ok(h.to_handle()),
                        Err(_) => return Err(Unsupported("struct-named-body")),
                    }
                }
                return Ok(shell);
            }
            let layout = t.layout();
            let fields = t
                .fields()
                .map(|f| self.remap_type(src, dst, f))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(StructType::get_unnamed(dst, (fields, layout)).to_handle());
        }
        Err(Unsupported("type-kind"))
    }

    /// Remap one attribute object (nested or top-level) into `dst`,
    /// cloning leaf contents verbatim. `ident_remap` rewrites the callee
    /// identifiers of direct calls (minted per-context by `State::ident`).
    fn remap_attr_obj(
        &mut self,
        src: &Context,
        dst: &Context,
        obj: &dyn pliron::attribute::Attribute,
    ) -> Result<AttrObj, Unsupported> {
        macro_rules! leaf {
            ($t:ty) => {
                if let Some(concrete) = obj.downcast_ref::<$t>() {
                    return Ok(Box::new(concrete.clone()));
                }
            };
        }
        // Type-embedding and container kinds first.
        if let Some(t) = obj.downcast_ref::<TypeAttr>() {
            let h = self.remap_type(src, dst, t.clone().into())?;
            return Ok(Box::new(TypeAttr::new(h)));
        }
        if let Some(z) = obj.downcast_ref::<ZeroAttr>() {
            let h = self.remap_type(src, dst, z.0)?;
            return Ok(Box::new(ZeroAttr(h)));
        }
        if let Some(z) = obj.downcast_ref::<UndefAttr>() {
            let h = self.remap_type(src, dst, z.0)?;
            return Ok(Box::new(UndefAttr(h)));
        }
        if let Some(z) = obj.downcast_ref::<PoisonAttr>() {
            let h = self.remap_type(src, dst, z.0)?;
            return Ok(Box::new(PoisonAttr(h)));
        }
        if let Some(v) = obj.downcast_ref::<VecAttr>() {
            let elems = v
                .0
                .iter()
                .map(|e| self.remap_attr_obj(src, dst, &**e))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Box::new(VecAttr::new(elems)));
        }
        if let Some(d) = obj.downcast_ref::<DictAttr>() {
            // Dict values are interned ids in the source context.
            let mut out = AttributeDict::default();
            for (k, &id) in d.0 .0.iter() {
                let nid = self.remap_attr(src, dst, id)?;
                out.0.insert(k.clone(), nid);
            }
            return Ok(Box::new(DictAttr(out)));
        }
        // The LLVM attribute bag on call/func ops: plain data except
        // `byval`-style type-valued entries, which embed a TypeHandle.
        if let Some(la) = obj.downcast_ref::<pliron_llvm::llvm_attrs::LlvmAttributesAttr>() {
            let mut out = pliron_llvm::llvm_attrs::LlvmAttributesAttr::new();
            for (name, val) in la.iter() {
                let nv = match val {
                    pliron_llvm::llvm_attrs::LlvmAttrValue::Type(ty) => {
                        pliron_llvm::llvm_attrs::LlvmAttrValue::Type(self.remap_type(src, dst, *ty)?)
                    }
                    other => other.clone(),
                };
                out.set(name, nv);
            }
            return Ok(Box::new(out));
        }
        if obj.downcast_ref::<SplatAttr>().is_some() {
            return Err(Unsupported("attr-splat"));
        }
        if obj.downcast_ref::<AggregateAttr>().is_some() {
            return Err(Unsupported("attr-aggregate"));
        }
        if obj.downcast_ref::<SymbolAddrAttr>().is_some() {
            return Err(Unsupported("attr-symaddr"));
        }
        if let Some(ia) = obj.downcast_ref::<IntegerAttr>() {
            let h = self.remap_type(src, dst, ia.get_type().into())?;
            let th = pliron::r#type::TypedHandle::<pliron::builtin::types::IntegerType>::from_handle(h, dst)
                .map_err(|_| Unsupported("int-attr-type"))?;
            return Ok(Box::new(IntegerAttr::new(th, ia.value())));
        }
        if let Some(cv) = obj.downcast_ref::<CaseValuesAttr>() {
            let vals = cv
                .0
                .iter()
                .map(|ia| {
                    let h = self.remap_type(src, dst, ia.get_type().into())?;
                    let th = pliron::r#type::TypedHandle::<pliron::builtin::types::IntegerType>::from_handle(h, dst)
                        .map_err(|_| Unsupported("int-attr-type"))?;
                    Ok(IntegerAttr::new(th, ia.value()))
                })
                .collect::<Result<Vec<_>, Unsupported>>()?;
            return Ok(Box::new(CaseValuesAttr(vals)));
        }
        // Known leaves: plain data, cloned verbatim. Anything not in this
        // list is a coverage bailout — copying it verbatim could smuggle a
        // source-context handle into the destination.
        leaf!(IdentifierAttr);
        leaf!(StringAttr);
        leaf!(BoolAttr);
        leaf!(FPHalfAttr);
        leaf!(FPBFloatAttr);
        leaf!(FPSingleAttr);
        leaf!(FPDoubleAttr);
        leaf!(UnitAttr);
        leaf!(OperandSegmentSizesAttr);
        leaf!(GivenNamesAttr);
        leaf!(IntegerOverflowFlagsAttr);
        leaf!(FastmathFlagsAttr);
        leaf!(GepNoWrapFlagsAttr);
        leaf!(GepIndicesAttr);
        leaf!(InsertExtractValueIndicesAttr);
        leaf!(AlignmentAttr);
        leaf!(AddressSpaceAttr);
        leaf!(BytesAttr);
        leaf!(ShuffleVectorMaskAttr);
        leaf!(ICmpPredicateAttr);
        leaf!(FCmpPredicateAttr);
        leaf!(LinkageAttr);
        leaf!(AtomicOrderingAttr);
        leaf!(AtomicRmwKindAttr);
        leaf!(SyncScopeAttr);
        Err(Unsupported("attr-kind"))
    }

    /// Remap an interned attribute id, memoized: each distinct attribute
    /// is re-interned once per replication, not once per use.
    pub fn remap_attr(&mut self, src: &Context, dst: &Context, id: AttrInstId) -> Result<AttrInstId, Unsupported> {
        if let Some(&a) = self.amap.get(&id) {
            return Ok(a);
        }
        let obj = self.remap_attr_obj(src, dst, &**attr_get(src, id))?;
        let nid = attr_intern(dst, obj);
        self.amap.insert(id, nid);
        Ok(nid)
    }

    fn remap_dict(
        &mut self,
        src: &Context,
        dst: &Context,
        dict: &AttributeDict,
        callee_key: &Identifier,
        remap_ident: &mut dyn FnMut(&Identifier) -> Identifier,
    ) -> Result<AttributeDict, Unsupported> {
        let mut out = AttributeDict::default();
        for (k, &id) in dict.0.iter() {
            // Direct-call callee identifiers are per-context mints of the
            // callee's symbol; they are re-minted in the destination in
            // first-use order (the order construction would have used).
            if k == callee_key
                && let Some(ia) = attr_get(src, id).downcast_ref::<IdentifierAttr>()
            {
                let ni: Identifier = remap_ident(ia.as_ref());
                out.0.insert(k.clone(), attr_intern(dst, Box::new(IdentifierAttr::new(ni))));
                continue;
            }
            let nid = self.remap_attr(src, dst, id)?;
            out.0.insert(k.clone(), nid);
        }
        Ok(out)
    }
}

/// The attribute key under which `llvm.call` stores a direct callee —
/// `IdentifierAttr` values there are per-context mints, remapped through
/// the destination's `State::ident`.
pub fn call_callee_key() -> Identifier {
    // The derive-generated dict key for `llvm.call`'s direct callee.
    Identifier::new("llvm_call_callee")
}

/// Clone the body of `src_func` (in `src`) into the already-declared
/// `dst_func` (in `dst`, empty region). On success the destination body is
/// a complete independent copy; `XClone` carries the op/value/block
/// mapping for `State` side-table replication.
///
/// `remap_ident` is applied to direct-call callee identifiers — wire it
/// to the destination's `State::ident` (via the symbol the template
/// minted them from).
pub fn clone_func_body(
    src: &Context,
    dst: &mut Context,
    src_func: Ptr<Operation>,
    dst_func: Ptr<Operation>,
    remap_ident: &mut dyn FnMut(&Identifier) -> Identifier,
) -> Result<XClone, Unsupported> {
    let mut xc = XClone::new();
    clone_func_body_into(src, dst, src_func, dst_func, remap_ident, &mut xc)?;
    Ok(xc)
}

/// [`clone_func_body`] with a caller-owned mapping — a caller can pre-run
/// the type/attr remapping as a failure check (interning into `dst` is
/// harmless even if the clone is then abandoned); with the memos warm the
/// clone itself cannot fail on remapping.
pub fn clone_func_body_into(
    src: &Context,
    dst: &mut Context,
    src_func: Ptr<Operation>,
    dst_func: Ptr<Operation>,
    remap_ident: &mut dyn FnMut(&Identifier) -> Identifier,
    xc: &mut XClone,
) -> Result<(), Unsupported> {
    let callee_key = call_callee_key();
    let src_region = src_func.deref(src).get_region(src, 0);
    // A predeclared function has no region yet (predefine creates the
    // shell; define fills it) — add it the way the define path does.
    let dst_region = if dst_func.deref(dst).num_regions() == 0 {
        Operation::add_region(dst_func, dst)
    } else {
        dst_func.deref(dst).get_region(dst, 0)
    };
    let blocks: Vec<Ptr<BasicBlock>> = src_region.deref(src).iter(src).collect();

    // Phase 1: block shells with remapped argument types.
    for &sb in &blocks {
        let (arg_types, label, attrs, loc) = {
            let br = sb.deref(src);
            let arg_types: Vec<TypeHandle> = br
                .arguments(src)
                .map(|a| a.get_type(src))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|t| xc.remap_type(src, dst, t))
                .collect::<Result<Vec<_>, _>>()?;
            (
                arg_types,
                br.label(),
                match br.attributes_opt() {
                    Some(d) => xc.remap_dict(src, dst, d, &callee_key, remap_ident)?,
                    None => pliron::attribute::AttributeDict::default(),
                },
                br.loc_owned(),
            )
        };
        if matches!(loc, pliron::location::Location::Dbg(_)) {
            return Err(Unsupported("dbg-loc"));
        }
        let nb = BasicBlock::new(dst, label, arg_types);
        nb.insert_at_back(dst_region, dst);
        {
            let mut nr = nb.deref_mut(dst);
            nr.set_attr_dict(attrs);
            nr.set_loc(loc);
        }
        for (old, new) in sb.deref(src).arguments(src).zip(nb.deref(dst).arguments(dst)) {
            xc.vmap.insert(old, new);
        }
        xc.bmap.insert(sb, nb);
    }

    // Phase 2: op shells (no operands), in block list order.
    let mut block_ops: Vec<Vec<Ptr<Operation>>> = Vec::with_capacity(blocks.len());
    for &sb in &blocks {
        let ops: Vec<Ptr<Operation>> = sb.deref(src).iter(src).collect();
        let nb = xc.bmap[&sb];
        for &sop in &ops {
            let shell = {
                let or = sop.deref(src);
                let result_types: Vec<TypeHandle> = or
                    .result_types(src)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|t| xc.remap_type(src, dst, t))
                    .collect::<Result<Vec<_>, _>>()?;
                let successors: Vec<Ptr<BasicBlock>> = or
                    .successors(src)
                    .map(|b| *xc.bmap.get(&b).unwrap_or(&b))
                    .collect();
                let num_operands = or.get_num_operands();
                let num_regions = or.num_regions();
                let attrs = xc.remap_dict(src, dst, &or.attr_dict(src), &callee_key, remap_ident)?;
                let loc = or.loc_owned();
                if matches!(loc, pliron::location::Location::Dbg(_)) {
                    return Err(Unsupported("dbg-loc"));
                }
                let concrete = Operation::concrete_op_info_in(sop, src);
                drop(or);
                let new_op = Operation::new(
                    dst,
                    concrete,
                    result_types,
                    Vec::with_capacity(num_operands),
                    successors,
                    num_regions,
                );
                {
                    let mut nr = new_op.deref_mut(dst);
                    nr.set_attr_dict(dst, &attrs);
                    nr.set_loc(loc);
                }
                new_op
            };
            shell.insert_at_back(nb, dst);
            xc.omap.insert(sop, shell);
            for (old, new) in sop.deref(src).results(src).zip(shell.deref(dst).results(dst)) {
                xc.vmap.insert(old, new);
            }
        }
        block_ops.push(ops);
    }

    // Phase 3: operands and nested regions.
    for ops in &block_ops {
        for &sop in ops {
            let nop = xc.omap[&sop];
            let operands: Vec<Value> = sop
                .deref(src)
                .operands(src)
                .map(|v| xc.vmap.get(&v).copied().ok_or(()))
                .collect::<Result<Vec<_>, ()>>()
                .map_err(|_| Unsupported("operand-outside-body"))?;
            Operation::set_operands(nop, dst, operands);
            let num_regions = sop.deref(src).num_regions();
            for r in 0..num_regions {
                // Function-body ops in the llvm dialect don't nest
                // regions; if one ever does, bail rather than copy wrong.
                if sop.deref(src).get_region(src, r).deref(src).iter(src).next().is_some() {
                    return Err(Unsupported("nested-region"));
                }
            }
        }
    }
    Ok(())
}


/// Failure check pass: run every type/attr remapping the clone of
/// `src_func` would need, interning into `dst` (harmless even when the
/// clone is abandoned afterwards) and checking the structural bailouts
/// (debug locations, nested regions). After a Ok, [`clone_func_body_into`]
/// with the same `xc` cannot fail on remapping.
pub fn prescan_func_body(
    src: &Context,
    dst: &Context,
    src_func: Ptr<Operation>,
    remap_ident: &mut dyn FnMut(&Identifier) -> Identifier,
    xc: &mut XClone,
) -> Result<(), Unsupported> {
    let callee_key = call_callee_key();
    let src_region = src_func.deref(src).get_region(src, 0);
    for sb in src_region.deref(src).iter(src).collect::<Vec<_>>() {
        {
            let br = sb.deref(src);
            for a in br.arguments(src) {
                let t = a.get_type(src);
                xc.remap_type(src, dst, t)?;
            }
            if let Some(d) = br.attributes_opt() {
                xc.remap_dict(src, dst, d, &callee_key, remap_ident)?;
            }
            if br.dbg_loc() != 0 || matches!(br.loc(), pliron::location::Location::Dbg(_)) {
                return Err(Unsupported("dbg-loc"));
            }
        }
        for sop in sb.deref(src).iter(src).collect::<Vec<_>>() {
            let or = sop.deref(src);
            for t in or.result_types(src).collect::<Vec<_>>() {
                xc.remap_type(src, dst, t)?;
            }
            xc.remap_dict(src, dst, &or.attr_dict(src), &callee_key, remap_ident)?;
            if or.dbg_loc() != 0 || matches!(or.loc(), pliron::location::Location::Dbg(_)) {
                return Err(Unsupported("dbg-loc"));
            }
            for r in 0..or.num_regions() {
                if or.get_region(src, r).deref(src).iter(src).next().is_some() {
                    return Err(Unsupported("nested-region"));
                }
            }
        }
    }
    Ok(())
}
