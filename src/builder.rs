//! `BuilderMethods` emitting pliron LLVM-dialect operations.

use std::num::NonZero;
use std::ops::Deref;

use pliron::basic_block::BasicBlock;
use pliron::builtin::attributes::{IntegerAttr, StringAttr};
use pliron::builtin::op_interfaces::CallOpCallable;
use pliron::builtin::types::IntegerType;
use pliron::context::{Context, Ptr};
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, TypedHandle};
use pliron::utils::apint::APInt;
use pliron::value::Value;
use pliron_llvm::attributes::{
    AtomicOrderingAttr, FCmpPredicateAttr, FastmathFlagsAttr, ICmpPredicateAttr, SyncScopeAttr,
};
use pliron_llvm::op_interfaces::{BinArithOp, CastOpInterface};
use pliron_llvm::ops::*;
use pliron_llvm::types::FuncType;
use rustc_abi::{Align, BackendRepr, HasDataLayout, Scalar, Size, TargetDataLayout, WrappingRange};
use rustc_codegen_ssa::MemFlags;
use rustc_codegen_ssa::common::{
    AtomicRmwBinOp, IntPredicate, RealPredicate, SynchronizationScope,
};
use rustc_codegen_ssa::mir::operand::{OperandRef, OperandValue};
use rustc_codegen_ssa::mir::place::PlaceRef;
use rustc_codegen_ssa::traits::*;
use rustc_middle::ty::layout::{
    FnAbiError, FnAbiOfHelpers, FnAbiRequest, HasTyCtxt, HasTypingEnv, LayoutError,
    LayoutOfHelpers, TyAndLayout,
};
use rustc_middle::ty::{self, AtomicOrdering, Instance, Ty, TyCtxt};
use rustc_span::Span;
use rustc_target::callconv::FnAbi;
use rustc_target::spec::{HasTargetSpec, Target};

use crate::context::{CallInfo, CodegenCx, ConstVal, Exts};
use crate::types::TyK;

pub struct Builder<'a, 'tcx> {
    pub cx: &'a CodegenCx<'tcx>,
    pub block: Ptr<BasicBlock>,
}

impl<'a, 'tcx> Deref for Builder<'a, 'tcx> {
    type Target = CodegenCx<'tcx>;
    fn deref(&self) -> &Self::Target {
        self.cx
    }
}

impl<'a, 'tcx> BackendTypes for Builder<'a, 'tcx> {
    type Function = Ptr<Operation>;
    type BasicBlock = Ptr<BasicBlock>;
    /// Funclet token: the exception value the pad delivered (`pliron.eh.exn`).
    type Funclet = Value;
    type Value = Value;
    type Type = TypeHandle;
    type FunctionSignature = TypeHandle;
    type DIScope = u32;
    type DILocation = u32;
    type DIVariable = u32;
}

impl<'a, 'tcx> HasTyCtxt<'tcx> for Builder<'a, 'tcx> {
    fn tcx(&self) -> TyCtxt<'tcx> {
        self.cx.tcx
    }
}
impl<'a, 'tcx> HasDataLayout for Builder<'a, 'tcx> {
    fn data_layout(&self) -> &TargetDataLayout {
        self.cx.data_layout()
    }
}
impl<'a, 'tcx> HasTargetSpec for Builder<'a, 'tcx> {
    fn target_spec(&self) -> &Target {
        self.cx.target_spec()
    }
}
impl<'a, 'tcx> HasTypingEnv<'tcx> for Builder<'a, 'tcx> {
    fn typing_env(&self) -> ty::TypingEnv<'tcx> {
        self.cx.typing_env()
    }
}
impl<'a, 'tcx> LayoutOfHelpers<'tcx> for Builder<'a, 'tcx> {
    fn handle_layout_err(&self, err: LayoutError<'tcx>, span: Span, ty: Ty<'tcx>) -> ! {
        self.cx.handle_layout_err(err, span, ty)
    }
}
impl<'a, 'tcx> FnAbiOfHelpers<'tcx> for Builder<'a, 'tcx> {
    fn handle_fn_abi_err(&self, err: FnAbiError<'tcx>, span: Span, req: FnAbiRequest<'tcx>) -> ! {
        self.cx.handle_fn_abi_err(err, span, req)
    }
}

fn ord(o: AtomicOrdering) -> AtomicOrderingAttr {
    match o {
        AtomicOrdering::Relaxed => AtomicOrderingAttr::Monotonic,
        AtomicOrdering::Acquire => AtomicOrderingAttr::Acquire,
        AtomicOrdering::Release => AtomicOrderingAttr::Release,
        AtomicOrdering::AcqRel => AtomicOrderingAttr::AcqRel,
        AtomicOrdering::SeqCst => AtomicOrderingAttr::SeqCst,
    }
}

impl<'a, 'tcx> Builder<'a, 'tcx> {
    fn push(&mut self, op: Ptr<Operation>) -> Option<Value> {
        let ctx = self.cx.pctx.borrow();
        op.insert_at_back(self.block, &ctx);
        let l = self.cx.dbg_cur.get();
        if l != 0 {
            use pliron::location::Located;
            op.deref_mut(&ctx).set_loc(pliron::location::Location::Dbg(l));
        }
        let o = op.deref(&ctx);
        (o.get_num_results() > 0).then(|| o.get_result(&ctx, 0))
    }

    fn mk_op<T: Op>(&mut self, f: impl FnOnce(&mut Context) -> T) -> Ptr<Operation> {
        let p = f(&mut self.cx.pctx.borrow_mut()).get_operation();
        self.push(p);
        p
    }

    /// Record a pointer load whose layout excludes null (`!nonnull` in LLVM).
    fn scalar_nonnull(&mut self, load: Value, s: rustc_abi::Scalar) {
        if matches!(s.primitive(), rustc_abi::Primitive::Pointer(_))
            && !s.valid_range(&*self).contains(0)
        {
            self.nonnull_metadata(load);
        }
        if matches!(s.primitive(), rustc_abi::Primitive::Int(..)) && !s.is_always_valid(&*self) {
            let r = s.valid_range(&*self);
            self.range_metadata(load, r);
        }
    }

    pub(crate) fn mark_volatile(&mut self, volatile: bool) {
        if volatile {
            use pliron::linked_list::ContainsLinkedList;
            let tail = self.block.deref(&self.cx.pctx.borrow()).get_tail().unwrap();
            self.st.borrow_mut().volatile.insert(tail);
        }
    }

    /// The current block's tail op, if any.
    pub(crate) fn tail_op(&mut self) -> Option<Ptr<Operation>> {
        use pliron::linked_list::ContainsLinkedList;
        self.block.deref(&self.cx.pctx.borrow()).get_tail()
    }

    /// Mark every op appended to the current block after `prev` (`None`
    /// marks all of them) volatile. Shared helpers like
    /// `OperandValue::store` emit several ops without threading the flag
    /// through, so the tail-only `mark_volatile` is not enough.
    pub(crate) fn mark_ops_volatile(&mut self, prev: Option<Ptr<Operation>>) {
        use pliron::linked_list::ContainsLinkedList;
        let cx = self.cx.pctx.borrow();
        let mut mark = prev.is_none();
        let mut ops = Vec::new();
        for op in self.block.deref(&*cx).iter(&*cx) {
            if mark {
                ops.push(op);
            }
            if Some(op) == prev {
                mark = true;
            }
        }
        drop(cx);
        let mut st = self.st.borrow_mut();
        for op in ops {
            st.volatile.insert(op);
        }
    }

    pub(crate) fn mk<T: Op>(&mut self, f: impl FnOnce(&mut Context) -> T) -> Value {
        let p = f(&mut self.cx.pctx.borrow_mut()).get_operation();
        self.push(p).expect("op has no result")
    }

    fn bin<T: BinArithOp>(&mut self, a: Value, b: Value) -> Value {
        self.mk(|c| T::new(c, a, b))
    }

    /// Integer op that carries (empty) overflow flags, as the printer requires.
    // r[impl front.ir.noflags]
    fn binf<T: pliron_llvm::op_interfaces::IntBinArithOpWithOverflowFlag>(
        &mut self,
        a: Value,
        b: Value,
    ) -> Value {
        self.binf_nw::<T>(a, b, false, false)
    }

    /// `binf` with rustc's no-wrap promise (`unchecked_*`): the op's
    /// `nsw`/`nuw` overflow flags.
    fn binf_nw<T: pliron_llvm::op_interfaces::IntBinArithOpWithOverflowFlag>(
        &mut self,
        a: Value,
        b: Value,
        nsw: bool,
        nuw: bool,
    ) -> Value {
        let flags = pliron_llvm::attributes::IntegerOverflowFlagsAttr { nsw, nuw };
        self.mk(|c| T::new_with_overflow_flag(c, a, b, flags))
    }

    /// Records a fact rustc gave on the op defining `v` as a `pliron.*`
    /// attribute (op attributes travel with the op when a pass clones it).
    /// Facts the LLVM dialect has no field for: `trunc nuw/nsw`, `or
    /// disjoint`, `exact` division, load `range`s, cold switch cases, loop
    /// hints (`pliron_ir_opt::facts` reads them).
    fn note_op<A: pliron::attribute::Attribute>(
        &mut self,
        op: Ptr<Operation>,
        key: pliron::identifier::Identifier,
        attr: A,
    ) {
        let c = self.cx.pctx.borrow();
        op.deref_mut(&c).attributes.set(&c, key, attr);
    }

    fn note(&mut self, v: Value, key: pliron::identifier::Identifier) {
        if let Some(op) = v.defining_op() {
            self.note_op(op, key, pliron::builtin::attributes::BoolAttr::new(true));
        }
    }

    /// rustc's alignment for a load or store (the op's `llvm_alignment`).
    fn set_align(&mut self, op: Option<Ptr<Operation>>, align: Align) {
        use pliron_llvm::op_interfaces::AlignableOpInterface;
        let Some(op) = op else { return };
        let c = self.cx.pctx.borrow();
        let n = align.bytes() as u32;
        if let Some(l) = Operation::get_op::<LoadOp>(op, &c) {
            l.set_alignment(&c, n);
        } else if let Some(st) = Operation::get_op::<StoreOp>(op, &c) {
            st.set_alignment(&c, n);
        }
    }

    /// The last op of the current block (a terminator just emitted).
    fn last_op(&self) -> Option<Ptr<Operation>> {
        use pliron::linked_list::ContainsLinkedList;
        let c = self.cx.pctx.borrow();
        self.block.deref(&c).get_tail()
    }

    fn cast<T: CastOpInterface>(&mut self, v: Value, ty: TypeHandle) -> Value {
        self.mk(|c| T::new(c, v, ty))
    }

    pub fn intrinsic(&mut self, name: &str, ret: TypeHandle, args: &[Value]) -> Value {
        let tys: Vec<_> = args.iter().map(|a| self.ty_of(*a)).collect();
        let fty = self.type_func(&tys, ret);
        let p = {
            let mut c = self.cx.pctx.borrow_mut();
            let fty = TypedHandle::<FuncType>::from_handle(fty, &c).unwrap();
            CallIntrinsicOp::new(
                &mut c,
                StringAttr::new(name.to_string()),
                fty,
                args.to_vec(),
            )
            .get_operation()
        };
        self.st.borrow_mut().intrinsics.insert(p, name.to_string());
        self.push(p).unwrap_or_else(|| self.const_undef(ret))
    }

    pub fn call_raw(
        &mut self,
        fn_ty: TypeHandle,
        callee: Value,
        args: &[Value],
        exts: Exts,
    ) -> Value {
        let (callable, callee_sym) = match self.cval(callee) {
            Some(ConstVal::Sym { sym, off: 0 }) if self.st.borrow().funcs.contains_key(&sym) => {
                (CallOpCallable::Direct(self.ident(&sym)), Some(sym))
            }
            _ => (CallOpCallable::Indirect(callee), None),
        };
        let p = {
            let mut c = self.cx.pctx.borrow_mut();
            let fty = TypedHandle::<FuncType>::from_handle(fn_ty, &c).unwrap();
            CallOp::new(&mut c, callable, fty, args.to_vec()).get_operation()
        };
        self.st.borrow_mut().calls.insert(
            p,
            CallInfo {
                fn_ty,
                exts,
                foreign: false,
                cc: None,
                tail: false,
                nocap: None,
                sret_nocap: false,
                arg_extent: None,
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: callee_sym,
                noret: false,
            },
        );
        self.st.borrow_mut().last_call = Some(p);
        let ret = match self.kind(fn_ty) {
            TyK::Func(r, ..) => r,
            _ => unreachable!(),
        };
        self.push(p).unwrap_or_else(|| self.const_undef(ret))
    }

    pub fn call_sym(&mut self, sym: &str, ret: TypeHandle, args: &[Value]) -> Value {
        let tys: Vec<_> = args.iter().map(|a| self.ty_of(*a)).collect();
        let fty = self.type_func(&tys, ret);
        self.declare_fn_sym(sym, fty, cranelift_module::Linkage::Import, Exts::default());
        let f = self.sym_addr(sym);
        self.call_raw(fty, f, args, Exts::default())
    }

    /// `call_sym` to a never-defined `__pliron_bb*` barrier symbol. The
    /// bodiless callee is opaque to every pliron pass (nowrite marks the
    /// caller writing, nocapture captures the args, retarg can't fold the
    /// result); `lower.rs` sees the flag and emits the CLIF `black_box`
    /// op — a `~{memory}` clobber emitting zero machine instructions —
    /// instead of a call. wasm lowers CallOps to real wasm calls, so it
    /// must not take this path.
    pub fn call_bb(&mut self, sym: &str, ret: TypeHandle, args: &[Value]) -> Value {
        let v = self.call_sym(sym, ret, args);
        let mut st = self.st.borrow_mut();
        if let Some(p) = st.last_call {
            st.calls.get_mut(p).unwrap().bb = true;
        }
        v
    }

    fn parent_fn(&self) -> Ptr<Operation> {
        let ctx = self.cx.pctx.borrow();
        self.block.deref(&ctx).get_parent_op(&ctx).unwrap()
    }

    /// `PLIRON_DEVIRT=1` without a profile: lower the virtual call `virt` through `llfn`
    /// (the pointer loaded from the vtable) as a chain of
    /// `llfn == &<Impl as Trait>::method` guards, each with a direct call,
    /// ending in the original indirect call (see `devirt.rs`). `catch` is
    /// the unwind destination when the call is an `invoke`; every arm's
    /// call gets it. Returns `None` (nothing emitted) when the site has no
    /// usable target. The builder is left in the merge block.
    fn devirt_call(
        &mut self,
        llty: TypeHandle,
        fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
        llfn: Value,
        return_slot: ReturnSlot<Value>,
        args: &[Value],
        funclet: Option<&Value>,
        virt: Instance<'tcx>,
        catch: Option<Ptr<BasicBlock>>,
    ) -> Option<Value> {
        let ty::InstanceKind::Virtual(method, _) = virt.def else {
            return None;
        };
        let targets = crate::devirt::candidates(self.cx, virt, fn_abi).and_then(crate::devirt::plan);
        let (caller, what) = if pliron_cfg::remarks_on() {
            (
                self.fn_sym(self.parent_fn()),
                ty::print::with_no_trimmed_paths!(self.tcx.def_path_str(method)),
            )
        } else {
            (String::new(), String::new())
        };
        match &targets {
            Ok((t, note)) => pliron_cfg::remark!("devirt", caller, what; "guarded {} target(s){} [{note}]: {}",
                t.len(),
                if catch.is_some() { " (invoke)" } else { "" },
                t.iter().map(|i| self.tcx.symbol_name(*i).name).collect::<Vec<_>>().join(" ")),
            Err(why) => pliron_cfg::remark!("devirt", caller, what; "reject ({why})"),
        }
        let targets = targets.ok()?.0;
        let ret = match self.kind(llty) {
            TyK::Func(r, ..) => r,
            _ => return None,
        };
        let void = matches!(self.kind(ret), TyK::Void);
        // The merge block takes the result as a block argument.
        let merge = {
            let f = self.parent_fn();
            let mut ctx = self.cx.pctx.borrow_mut();
            let region = f.deref(&ctx).get_region(&ctx, 0);
            let bb = BasicBlock::new(&mut ctx, None, if void { vec![] } else { vec![ret] });
            bb.insert_at_back(region, &ctx);
            bb
        };
        let arm = |bx: &mut Self, callee: Value, abi: &FnAbi<'tcx, Ty<'tcx>>, inst| {
            bx.st.borrow_mut().last_call = None;
            let v = bx.call(llty, None, Some(abi), callee, return_slot, args, funclet, inst);
            let last = bx.st.borrow_mut().last_call.take();
            if let (Some(catch), Some(op)) = (catch, last) {
                bx.st.borrow_mut().invokes.insert(op, (catch, false));
            }
            bx.mk_op(|c| BrOp::new(c, merge, if void { vec![] } else { vec![v] }));
        };
        let guards: Vec<_> = targets.iter().map(|_| self.append_sibling_block("devirt_guard")).collect();
        let fallback = self.append_sibling_block("devirt_fallback");
        self.br(guards[0]);
        for (k, t) in targets.into_iter().enumerate() {
            self.switch_to_block(guards[k]);
            let addr = self.get_fn_addr(t, None);
            let hit = self.append_sibling_block("devirt_hit");
            let eq = self.icmp(IntPredicate::IntEQ, llfn, addr);
            self.cond_br(eq, hit, guards.get(k + 1).copied().unwrap_or(fallback));
            self.switch_to_block(hit);
            let abi = self.fn_abi_of_instance(t, ty::List::empty());
            arm(self, addr, abi, Some(t));
        }
        self.switch_to_block(fallback);
        // `instance: None` — `call` reads it only for `Item` callees, and
        // it keeps this arm from being transformed again.
        arm(self, llfn, fn_abi, None);
        self.switch_to_block(merge);
        Some(if void {
            self.const_undef(ret)
        } else {
            let ctx = self.cx.pctx.borrow();
            merge.deref(&ctx).get_argument(&ctx, 0)
        })
    }
}

impl<'a, 'tcx> BuilderMethods<'a, 'tcx> for Builder<'a, 'tcx> {
    type CodegenCx = CodegenCx<'tcx>;

    fn build(cx: &'a CodegenCx<'tcx>, llbb: Ptr<BasicBlock>) -> Self {
        Builder { cx, block: llbb }
    }
    fn cx(&self) -> &CodegenCx<'tcx> {
        self.cx
    }
    fn llbb(&self) -> Ptr<BasicBlock> {
        self.block
    }
    fn set_span(&mut self, _span: Span) {}

    fn append_block(cx: &'a CodegenCx<'tcx>, llfn: Ptr<Operation>, name: &str) -> Ptr<BasicBlock> {
        let mut ctx = cx.pctx.borrow_mut();
        let f = Operation::get_op::<FuncOp>(llfn, &ctx).unwrap();
        if f.get_entry_block(&ctx).is_none() {
            // A new body: until rustc sets one, its ops have no location
            // (not the previous function's).
            cx.dbg_cur.set(0);
            let bb = f.get_or_create_entry_block(&mut ctx);
            // `PLIRON_FIELD_HEAT`: which backend block is MIR block N.
            crate::field_order::note_block(llfn, name, bb);
            return bb;
        }
        let region = llfn.deref(&ctx).get_region(&ctx, 0);
        let bb = BasicBlock::new(&mut ctx, None, vec![]);
        bb.insert_at_back(region, &ctx);
        crate::field_order::note_block(llfn, name, bb);
        bb
    }

    fn append_sibling_block(&mut self, name: &str) -> Ptr<BasicBlock> {
        let f = self.parent_fn();
        Self::append_block(self.cx, f, name)
    }

    fn switch_to_block(&mut self, llbb: Ptr<BasicBlock>) {
        self.block = llbb;
    }

    fn ret_void(&mut self) {
        self.mk_op(|c| ReturnOp::new(c, None));
    }
    fn ret(&mut self, v: Value) {
        self.mk_op(|c| ReturnOp::new(c, Some(v)));
    }
    fn br(&mut self, dest: Ptr<BasicBlock>) {
        self.mk_op(|c| BrOp::new(c, dest, vec![]));
    }
    fn cond_br(&mut self, cond: Value, then_llbb: Ptr<BasicBlock>, else_llbb: Ptr<BasicBlock>) {
        self.mk_op(|c| CondBrOp::new(c, cond, then_llbb, vec![], else_llbb, vec![]));
    }

    fn cond_br_with_expect(
        &mut self,
        cond: Value,
        then_llbb: Ptr<BasicBlock>,
        else_llbb: Ptr<BasicBlock>,
        expect: Option<bool>,
    ) {
        let op = self.mk_op(|c| CondBrOp::new(c, cond, then_llbb, vec![], else_llbb, vec![]));
        if let Some(e) = expect {
            self.st.borrow_mut().expect.insert(op, e);
        }
    }

    // r[impl front.ir.switch]
    /// `switch` with rustc's cold arms (`#[cold]` callees, `unlikely`):
    /// recorded on the emitted `SwitchOp` as `pliron_cold_cases`, the cold
    /// case indices plus `else` when the default is cold. A compare chain
    /// (`PLIRON_SWITCH=0`) carries none.
    fn switch_with_weights(
        &mut self,
        v: Value,
        else_llbb: Ptr<BasicBlock>,
        else_is_cold: bool,
        cases: impl ExactSizeIterator<Item = (u128, Ptr<BasicBlock>, bool)>,
    ) {
        let cases: Vec<_> = cases.collect();
        let mut cold: Vec<String> = cases.iter().enumerate().filter(|(_, c)| c.2).map(|(i, _)| i.to_string()).collect();
        if else_is_cold {
            cold.push("else".into());
        }
        let at = self.block;
        self.switch(v, else_llbb, cases.into_iter().map(|(val, bb, _)| (val, bb)));
        if !cold.is_empty() && self.block == at
            && let Some(op) = self.last_op()
            && Operation::is_op::<SwitchOp>(op, &self.cx.pctx.borrow())
        {
            self.note_op(op, pliron::ident!("pliron_cold_cases"), StringAttr::new(cold.join(",")));
        }
    }

    /// `br` with loop hints (`UnrollAttr`), kept on the branch as
    /// `pliron_loop_hints`.
    fn br_with_attrs(&mut self, dest: Ptr<BasicBlock>, loop_hint_attrs: &[rustc_attr_ir::UnrollAttr]) {
        self.br(dest);
        if !loop_hint_attrs.is_empty()
            && let Some(op) = self.last_op()
        {
            self.note_op(op, pliron::ident!("pliron_loop_hints"), StringAttr::new(format!("{loop_hint_attrs:?}")));
        }
    }

    fn switch(
        &mut self,
        v: Value,
        else_llbb: Ptr<BasicBlock>,
        cases: impl ExactSizeIterator<Item = (u128, Ptr<BasicBlock>)>,
    ) {
        let cases: Vec<_> = cases.collect();
        if cases.is_empty() {
            return self.br(else_llbb);
        }
        let ty = self.val_ty(v);
        // Prefer SwitchOp → dense_switch/`br_table` (wasm included).
        // Compare-chain fallback when `PLIRON_SWITCH=0`. Wasm used to
        // need `PLIRON_SWITCH_WASM` because waffle lacked SwitchOp
        // emit — stale; without SwitchOp, ifconv-style shapes clone
        // the from_str digit unroll (parse_only 7→45 muls).
        if crate::pass_enabled("PLIRON_SWITCH") {

            let w = self.int_width(ty) as usize;
            let cases = {
                let c = self.cx.pctx.borrow();
                let ity = TypedHandle::<IntegerType>::from_handle(ty, &c).unwrap();
                cases
                    .into_iter()
                    .map(|(val, dest)| {
                        let val = if w < 128 {
                            val & ((1u128 << w) - 1)
                        } else {
                            val
                        };
                        SwitchCase {
                            value: IntegerAttr::new(
                                ity,
                                APInt::from_u128(val, NonZero::new(w).unwrap()),
                            ),
                            dest,
                            dest_opds: vec![],
                        }
                    })
                    .collect::<Vec<_>>()
            };
            self.mk_op(|c| SwitchOp::new(c, v, else_llbb, vec![], cases));
            return;
        }
        let n = cases.len();
        for (i, (val, dest)) in cases.into_iter().enumerate() {
            let c = self.const_uint_big(ty, val);
            let cmp = self.icmp(IntPredicate::IntEQ, v, c);
            if i + 1 == n {
                self.cond_br(cmp, dest, else_llbb);
            } else {
                let next = self.append_sibling_block("switch");
                self.cond_br(cmp, dest, next);
                self.switch_to_block(next);
            }
        }
    }

    // r[impl front.eh.invoke]
    fn invoke(
        &mut self,
        llty: TypeHandle,
        fn_attrs: Option<&rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs>,
        fn_abi: Option<&FnAbi<'tcx, Ty<'tcx>>>,
        llfn: Value,
        return_slot: ReturnSlot<Value>,
        args: &[Value],
        then: Ptr<BasicBlock>,
        catch: Ptr<BasicBlock>,
        funclet: Option<&Value>,
        instance: Option<Instance<'tcx>>,
    ) -> Value {
        if let (Some(i), Some(abi)) = (instance, fn_abi)
            && matches!(i.def, ty::InstanceKind::Virtual(..))
            && crate::devirt::enabled()
            && let Some(r) =
                self.devirt_call(llty, abi, llfn, return_slot, args, funclet, i, Some(catch))
        {
            self.br(then);
            return r;
        }
        self.st.borrow_mut().last_call = None;
        let r = self.call(
            llty,
            fn_attrs,
            fn_abi,
            llfn,
            return_slot,
            args,
            funclet,
            instance,
        );
        let last = self.st.borrow_mut().last_call.take();
        if let Some(op) = last {
            self.st.borrow_mut().invokes.insert(op, (catch, false));
        }
        self.br(then);
        r
    }

    fn unreachable(&mut self) {
        self.mk_op(|c| UnreachableOp::new(c));
    }

    fn add(&mut self, a: Value, b: Value) -> Value {
        self.binf::<AddOp>(a, b)
    }
    fn fadd(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FAddOp>(a, b)
    }
    fn fadd_fast(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FAddOp>(a, b)
    }
    fn fadd_algebraic(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FAddOp>(a, b)
    }
    fn sub(&mut self, a: Value, b: Value) -> Value {
        self.binf::<SubOp>(a, b)
    }
    fn fsub(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FSubOp>(a, b)
    }
    fn fsub_fast(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FSubOp>(a, b)
    }
    fn fsub_algebraic(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FSubOp>(a, b)
    }
    fn mul(&mut self, a: Value, b: Value) -> Value {
        self.binf::<MulOp>(a, b)
    }
    // rustc's no-wrap promises: `nuw` (unsigned), `nsw` (signed), both (`su`).
    fn unchecked_uadd(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<AddOp>(a, b, false, true)
    }
    fn unchecked_sadd(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<AddOp>(a, b, true, false)
    }
    fn unchecked_suadd(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<AddOp>(a, b, true, true)
    }
    fn unchecked_usub(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<SubOp>(a, b, false, true)
    }
    fn unchecked_ssub(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<SubOp>(a, b, true, false)
    }
    fn unchecked_susub(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<SubOp>(a, b, true, true)
    }
    fn unchecked_umul(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<MulOp>(a, b, false, true)
    }
    fn unchecked_smul(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<MulOp>(a, b, true, false)
    }
    fn unchecked_sumul(&mut self, a: Value, b: Value) -> Value {
        self.binf_nw::<MulOp>(a, b, true, true)
    }
    /// `or disjoint`: no bit is set in both operands, so it is an add.
    fn or_disjoint(&mut self, a: Value, b: Value) -> Value {
        let v = self.or(a, b);
        self.note(v, pliron::ident!("pliron_disjoint"));
        v
    }
    /// `trunc nuw`: zero-extending the result gives back the operand.
    fn unchecked_utrunc(&mut self, v: Value, t: TypeHandle) -> Value {
        let r = self.trunc(v, t);
        self.note(r, pliron::ident!("pliron_trunc_nuw"));
        r
    }
    /// `trunc nsw`: sign-extending the result gives back the operand.
    fn unchecked_strunc(&mut self, v: Value, t: TypeHandle) -> Value {
        let r = self.trunc(v, t);
        self.note(r, pliron::ident!("pliron_trunc_nsw"));
        r
    }
    fn fmul(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FMulOp>(a, b)
    }
    fn fmul_fast(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FMulOp>(a, b)
    }
    fn fmul_algebraic(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FMulOp>(a, b)
    }
    fn udiv(&mut self, a: Value, b: Value) -> Value {
        self.bin::<UDivOp>(a, b)
    }
    /// `exact`: the division leaves no remainder.
    fn exactudiv(&mut self, a: Value, b: Value) -> Value {
        let v = self.bin::<UDivOp>(a, b);
        self.note(v, pliron::ident!("pliron_exact"));
        v
    }
    fn sdiv(&mut self, a: Value, b: Value) -> Value {
        self.bin::<SDivOp>(a, b)
    }
    fn exactsdiv(&mut self, a: Value, b: Value) -> Value {
        let v = self.bin::<SDivOp>(a, b);
        self.note(v, pliron::ident!("pliron_exact"));
        v
    }
    fn fdiv(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FDivOp>(a, b)
    }
    fn fdiv_fast(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FDivOp>(a, b)
    }
    fn fdiv_algebraic(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FDivOp>(a, b)
    }
    fn urem(&mut self, a: Value, b: Value) -> Value {
        self.bin::<URemOp>(a, b)
    }
    fn srem(&mut self, a: Value, b: Value) -> Value {
        self.bin::<SRemOp>(a, b)
    }
    fn frem(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FRemOp>(a, b)
    }
    fn frem_fast(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FRemOp>(a, b)
    }
    fn frem_algebraic(&mut self, a: Value, b: Value) -> Value {
        self.bin::<FRemOp>(a, b)
    }
    fn shl(&mut self, a: Value, b: Value) -> Value {
        self.binf::<ShlOp>(a, b)
    }
    fn lshr(&mut self, a: Value, b: Value) -> Value {
        self.bin::<LShrOp>(a, b)
    }
    fn ashr(&mut self, a: Value, b: Value) -> Value {
        self.bin::<AShrOp>(a, b)
    }
    fn and(&mut self, a: Value, b: Value) -> Value {
        self.bin::<AndOp>(a, b)
    }
    fn or(&mut self, a: Value, b: Value) -> Value {
        self.bin::<OrOp>(a, b)
    }
    fn xor(&mut self, a: Value, b: Value) -> Value {
        self.bin::<XorOp>(a, b)
    }

    fn neg(&mut self, v: Value) -> Value {
        let z = self.const_null(self.val_ty(v));
        self.sub(z, v)
    }
    fn fneg(&mut self, v: Value) -> Value {
        self.mk(|c| FNegOp::new_with_fast_math_flags(c, v, FastmathFlagsAttr::default()))
    }
    fn not(&mut self, v: Value) -> Value {
        let ones = self.const_int(self.val_ty(v), -1);
        self.xor(v, ones)
    }

    fn checked_binop(
        &mut self,
        oop: OverflowOp,
        ty: Ty<'tcx>,
        lhs: Value,
        rhs: Value,
    ) -> (Value, Value) {
        let signed = ty.is_signed();
        if !signed && matches!(oop, OverflowOp::Add | OverflowOp::Sub) {
            let (res, of) = match oop {
                OverflowOp::Add => {
                    let r = self.add(lhs, rhs);
                    (r, self.icmp(IntPredicate::IntULT, r, lhs))
                }
                _ => {
                    let r = self.sub(lhs, rhs);
                    (r, self.icmp(IntPredicate::IntULT, lhs, rhs))
                }
            };
            return (res, of);
        }
        let op = match oop {
            OverflowOp::Add => "add",
            OverflowOp::Sub => "sub",
            OverflowOp::Mul => "mul",
        };
        let name = format!("llvm.{}{op}.with.overflow", if signed { "s" } else { "u" });
        let ity = self.val_ty(lhs);
        let rty = self.type_struct(&[ity, self.type_i1()], false);
        let res = self.intrinsic(&name, rty, &[lhs, rhs]);
        (self.extract_value(res, 0), self.extract_value(res, 1))
    }

    fn from_immediate(&mut self, val: Value) -> Value {
        if matches!(self.kind(self.val_ty(val)), TyK::Int(1)) {
            self.zext(val, self.type_i8())
        } else {
            val
        }
    }
    fn to_immediate_scalar(&mut self, val: Value, scalar: Scalar) -> Value {
        if scalar.is_bool() {
            self.trunc(val, self.type_i1())
        } else {
            val
        }
    }

    // r[impl front.ir.align]
    fn alloca(&mut self, size: Size, align: Align) -> Value {
        let arr = self.type_array(self.type_i8(), size.bytes());
        let one = self.const_i32(1);
        // Like LLVM, hoist allocas to the entry block so they dominate every use.
        let op = AllocaOp::new(&mut self.cx.pctx.borrow_mut(), arr, one, 0).get_operation();
        let v = {
            use pliron::linked_list::ContainsLinkedList;
            let ctx = self.cx.pctx.borrow();
            let region = self
                .block
                .deref(&ctx)
                .get_parent_region()
                .expect("block has no region");
            let entry = region
                .deref(&ctx)
                .get_head()
                .expect("function has no entry block");
            op.insert_at_front(entry, &ctx);
            op.deref(&ctx).get_result(&ctx, 0)
        };
        self.st
            .borrow_mut()
            .allocas
            .insert(v, (size.bytes(), align.bytes()));
        v
    }

    fn alloca_with_ty(&mut self, layout: TyAndLayout<'tcx>) -> Value {
        self.alloca(layout.size, layout.align.abi)
    }

    fn load(&mut self, ty: TypeHandle, ptr: Value, align: Align) -> Value {
        let v = self.mk(|c| LoadOp::new(c, ptr, ty));
        self.set_align(v.defining_op(), align);
        v
    }
    fn volatile_load(&mut self, ty: TypeHandle, ptr: Value, _align: Align) -> Value {
        let v = self.mk(|c| LoadOp::new(c, ptr, ty));
        self.mark_volatile(true);
        v
    }
    fn atomic_load(
        &mut self,
        ty: TypeHandle,
        ptr: Value,
        order: AtomicOrdering,
        _volatile: bool,
        _size: Size,
    ) -> Value {
        self.mk(|c| AtomicLoadOp::new(c, ptr, ty, ord(order), SyncScopeAttr::System))
    }

    fn load_operand(&mut self, place: PlaceRef<'tcx, Value>) -> OperandRef<'tcx, Value> {
        if place.layout.is_zst() {
            return OperandRef::zero_sized(place.layout);
        }
        let val = if place.val.llextra.is_some() {
            OperandValue::Ref(place.val)
        } else if matches!(
            place.layout.backend_repr,
            BackendRepr::Scalar(_) | BackendRepr::SimdVector { .. }
        ) {
            let llty = self.backend_type(place.layout);
            let v = self.load(llty, place.val.llval, place.val.align);
            if let BackendRepr::Scalar(s) = place.layout.backend_repr {
                self.scalar_nonnull(v, s);
            }
            OperandValue::Immediate(match place.layout.backend_repr {
                BackendRepr::Scalar(s) => self.to_immediate_scalar(v, s),
                _ => v,
            })
        } else if let BackendRepr::ScalarPair { a, b, b_offset } = place.layout.backend_repr {
            let t0 = self.scalar_pair_element_backend_type(place.layout, 0, false);
            let t1 = self.scalar_pair_element_backend_type(place.layout, 1, false);
            let v0 = self.load(t0, place.val.llval, place.val.align);
            self.scalar_nonnull(v0, a);
            let v0 = self.to_immediate_scalar(v0, a);
            let off = self.const_usize(b_offset.bytes());
            let p1 = self.inbounds_ptradd(place.val.llval, off);
            let v1 = self.load(t1, p1, place.val.align.restrict_for_offset(b_offset));
            self.scalar_nonnull(v1, b);
            let v1 = self.to_immediate_scalar(v1, b);
            OperandValue::Pair(v0, v1)
        } else {
            OperandValue::Ref(place.val)
        };
        OperandRef {
            val,
            layout: place.layout,
            move_annotation: None,
        }
    }

    fn write_operand_repeatedly(
        &mut self,
        elem: OperandRef<'tcx, Value>,
        count: u64,
        dest: PlaceRef<'tcx, Value>,
    ) {
        let isize = self.type_isize();
        let ctr = self.alloca(Size::from_bytes(8), Align::EIGHT);
        let zero = self.const_usize(0);
        self.store(zero, ctr, Align::EIGHT);
        let head = self.append_sibling_block("repeat_head");
        let body = self.append_sibling_block("repeat_body");
        let next = self.append_sibling_block("repeat_next");
        self.br(head);
        self.switch_to_block(head);
        let i = self.load(isize, ctr, Align::EIGHT);
        let n = self.const_usize(count);
        let keep = self.icmp(IntPredicate::IntULT, i, n);
        self.cond_br(keep, body, next);
        self.switch_to_block(body);
        let sz = self.const_usize(elem.layout.size.bytes());
        let off = self.mul(i, sz);
        let p = self.inbounds_ptradd(dest.val.llval, off);
        let align = dest.val.align.restrict_for_offset(elem.layout.size);
        elem.val
            .store(self, PlaceRef::new_sized_aligned(p, elem.layout, align));
        let one = self.const_usize(1);
        let i2 = self.add(i, one);
        self.store(i2, ctr, Align::EIGHT);
        self.br(head);
        self.switch_to_block(next);
    }

    fn range_metadata(&mut self, load: Value, range: WrappingRange) {
        if range.start == 0
            && range.end == 1
            && crate::pass_enabled("PLIRON_BOOLRANGE")
            && let Some(op) = load.defining_op()
        {
            self.st.borrow_mut().bool01.insert(op);
        }
        // Every range, as `pliron_range = "start:end"` (wrapping, inclusive:
        // enum tags, `char`, `NonZero`, niches).
        if let Some(op) = load.defining_op() {
            let r = format!("{}:{}", range.start, range.end);
            self.note_op(op, pliron::ident!("pliron_range"), StringAttr::new(r));
        }
    }
    fn nonnull_metadata(&mut self, load: Value) {
        if let Some(op) = load.defining_op() {
            self.st.borrow_mut().nonnull.insert(op);
        }
    }

    fn store(&mut self, val: Value, ptr: Value, align: Align) -> Value {
        let op = self.mk_op(|c| StoreOp::new(c, val, ptr));
        self.set_align(Some(op), align);
        val
    }
    fn store_with_flags(&mut self, val: Value, ptr: Value, align: Align, flags: MemFlags) -> Value {
        self.store(val, ptr, align);
        self.mark_volatile(flags.contains(MemFlags::VOLATILE));
        val
    }
    fn atomic_store(
        &mut self,
        val: Value,
        ptr: Value,
        order: AtomicOrdering,
        _volatile: bool,
        _size: Size,
    ) {
        self.mk_op(|c| AtomicStoreOp::new(c, val, ptr, ord(order), SyncScopeAttr::System));
    }

    fn gep(&mut self, ty: TypeHandle, ptr: Value, indices: &[Value]) -> Value {
        let idx = indices.iter().map(|v| GepIndex::Value(*v)).collect();
        self.mk(|c| GetElementPtrOp::new(c, ptr, idx, ty))
    }
    fn inbounds_gep(&mut self, ty: TypeHandle, ptr: Value, indices: &[Value]) -> Value {
        let v = self.gep(ty, ptr, indices);
        if let Some(op) = v.defining_op() {
            self.st.borrow_mut().inbounds.insert(op);
        }
        v
    }
    /// `ptr.add(i)` and kin: rustc promises the indices are non-negative and
    /// the offset does not wrap unsigned. Kept as the op's `NUW` no-wrap flag
    /// (an op attribute, so it travels with the op when it is cloned): a
    /// GEP with a variable index then still has a lower bound on its offset
    /// (`nocapture`'s slot flows). `inbounds` stays in `State::inbounds`.
    fn inbounds_nuw_gep(&mut self, ty: TypeHandle, ptr: Value, indices: &[Value]) -> Value {
        let v = self.inbounds_gep(ty, ptr, indices);
        if let Some(op) = v.defining_op() {
            let mut c = self.cx.pctx.borrow_mut();
            if let Some(g) = Operation::get_op::<GetElementPtrOp>(op, &c) {
                let flags = g.no_wrap_flags(&c) | pliron_llvm::attributes::GepNoWrapFlags::NUW;
                g.set_attr_llvm_gep_no_wrap_flags(&mut c, flags.into());
            }
        }
        v
    }

    fn trunc(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<TruncOp>(v, t)
    }
    fn sext(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<SExtOp>(v, t)
    }
    fn zext(&mut self, v: Value, t: TypeHandle) -> Value {
        use pliron_llvm::op_interfaces::CastOpWithNNegInterface;
        self.mk(|c| ZExtOp::new_with_nneg(c, v, t, false))
    }
    fn fptoui_sat(&mut self, v: Value, t: TypeHandle) -> Value {
        self.intrinsic("llvm.fptoui.sat", t, &[v])
    }
    fn fptosi_sat(&mut self, v: Value, t: TypeHandle) -> Value {
        self.intrinsic("llvm.fptosi.sat", t, &[v])
    }
    fn fptoui(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<FPToUIOp>(v, t)
    }
    fn fptosi(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<FPToSIOp>(v, t)
    }
    fn uitofp(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<UIToFPOp>(v, t)
    }
    fn sitofp(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<SIToFPOp>(v, t)
    }
    fn fptrunc(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<FPTruncOp>(v, t)
    }
    fn fpext(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<FPExtOp>(v, t)
    }
    fn ptrtoint(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<PtrToIntOp>(v, t)
    }
    fn inttoptr(&mut self, v: Value, t: TypeHandle) -> Value {
        self.cast::<IntToPtrOp>(v, t)
    }
    fn bitcast(&mut self, v: Value, t: TypeHandle) -> Value {
        if self.val_ty(v) == t {
            v
        } else {
            self.cast::<BitcastOp>(v, t)
        }
    }
    fn intcast(&mut self, v: Value, t: TypeHandle, is_signed: bool) -> Value {
        let (fw, tw) = (self.int_width(self.val_ty(v)), self.int_width(t));
        if fw < tw {
            if is_signed {
                self.sext(v, t)
            } else {
                self.zext(v, t)
            }
        } else if fw > tw {
            self.trunc(v, t)
        } else {
            v
        }
    }
    fn pointercast(&mut self, v: Value, _t: TypeHandle) -> Value {
        v
    }

    fn icmp(&mut self, op: IntPredicate, a: Value, b: Value) -> Value {
        use IntPredicate::*;
        let p = match op {
            IntEQ => ICmpPredicateAttr::EQ,
            IntNE => ICmpPredicateAttr::NE,
            IntUGT => ICmpPredicateAttr::UGT,
            IntUGE => ICmpPredicateAttr::UGE,
            IntULT => ICmpPredicateAttr::ULT,
            IntULE => ICmpPredicateAttr::ULE,
            IntSGT => ICmpPredicateAttr::SGT,
            IntSGE => ICmpPredicateAttr::SGE,
            IntSLT => ICmpPredicateAttr::SLT,
            IntSLE => ICmpPredicateAttr::SLE,
        };
        let r = self.mk(|c| ICmpOp::new(c, p, a, b));
        // `x != null` for a later `assume` (rustc's `assume_nonnull`, e.g.
        // building a `NonNull`): see `ne_null` and `assume`. `x == null`
        // is recorded too — an `assume` of its `not` (`assume(!x.is_null())`)
        // means the same.
        if matches!(op, IntNE | IntEQ) {
            let zero = |v: Value| self.cx.const_to_opt_uint(v) == Some(0);
            let x = if zero(b) { Some(a) } else if zero(a) { Some(b) } else { None };
            if let (Some(x), Some(cop)) = (x, r.defining_op()) {
                if matches!(op, IntNE) {
                    self.st.borrow_mut().ne_null.insert(cop, x);
                } else {
                    self.st.borrow_mut().eq_null.insert(cop, x);
                }
            }
        }
        r
    }
    fn fcmp(&mut self, op: RealPredicate, a: Value, b: Value) -> Value {
        use RealPredicate::*;
        let p = match op {
            RealPredicateFalse => FCmpPredicateAttr::False,
            RealOEQ => FCmpPredicateAttr::OEQ,
            RealOGT => FCmpPredicateAttr::OGT,
            RealOGE => FCmpPredicateAttr::OGE,
            RealOLT => FCmpPredicateAttr::OLT,
            RealOLE => FCmpPredicateAttr::OLE,
            RealONE => FCmpPredicateAttr::ONE,
            RealORD => FCmpPredicateAttr::ORD,
            RealUNO => FCmpPredicateAttr::UNO,
            RealUEQ => FCmpPredicateAttr::UEQ,
            RealUGT => FCmpPredicateAttr::UGT,
            RealUGE => FCmpPredicateAttr::UGE,
            RealULT => FCmpPredicateAttr::ULT,
            RealULE => FCmpPredicateAttr::ULE,
            RealUNE => FCmpPredicateAttr::UNE,
            RealPredicateTrue => FCmpPredicateAttr::True,
        };
        self.mk(|c| FCmpOp::new(c, p, a, b))
    }

    fn memcpy(
        &mut self,
        dst: Value,
        _dst_align: Align,
        src: Value,
        _src_align: Align,
        size: Value,
        flags: MemFlags,
        _tt: Option<rustc_ast::expand::typetree::FncTree>,
    ) {
        let v = self.type_void();
        self.intrinsic("llvm.memcpy", v, &[dst, src, size]);
        self.mark_volatile(flags.contains(MemFlags::VOLATILE));
    }
    fn memmove(
        &mut self,
        dst: Value,
        _dst_align: Align,
        src: Value,
        _src_align: Align,
        size: Value,
        flags: MemFlags,
    ) {
        let v = self.type_void();
        self.intrinsic("llvm.memmove", v, &[dst, src, size]);
        self.mark_volatile(flags.contains(MemFlags::VOLATILE));
    }
    fn memset(
        &mut self,
        ptr: Value,
        fill_byte: Value,
        size: Value,
        _align: Align,
        flags: MemFlags,
    ) {
        let v = self.type_void();
        self.intrinsic("llvm.memset", v, &[ptr, fill_byte, size]);
        self.mark_volatile(flags.contains(MemFlags::VOLATILE));
    }

    fn vscale(&mut self, _ty: TypeHandle) -> Value {
        panic!("vscale is not supported by the pliron backend")
    }

    fn select(&mut self, cond: Value, then_val: Value, else_val: Value) -> Value {
        self.mk(|c| SelectOp::new(c, cond, then_val, else_val))
    }

    // r[impl front.abi.va-layout]
    fn va_arg(&mut self, list: Value, ty: TypeHandle) -> Value {
        // SysV `__va_list_tag`: the cursor lives in `overflow_arg_area` (+8);
        // gp/fp offsets are exhausted so every type takes the overflow path.
        // Each argument sits in an 8-byte slot aligned to its alignment (capped
        // at 16), matching the packing in the call lowering and what a foreign
        // callee's va_arg decodes from a forwarded VaList.
        let wasm = self.tcx().sess.target.is_like_wasm;
        let ctx = self.cx.pctx.borrow();
        let (size, align) = crate::types::size_align(&ctx, ty);
        // wasm C ABI: the slot holds a pointer to a caller-side copy for
        // aggregates other than single-element structs (va_indirect).
        let indirect = wasm && crate::types::va_indirect(&ctx, ty);
        drop(ctx);
        let ptr = self.type_ptr();
        let isize = self.type_isize();
        let i8t = self.type_i8();
        // The cursor's offset in the platform va_list (see `va_start`).
        let cur_off = if va_kind(self.tcx()) == VaKind::SysV { 8 } else { 0 };
        let cur_slot = if cur_off == 0 {
            list
        } else {
            self.gep(i8t, list, &[self.const_usize(cur_off)])
        };
        let cur_p = self.load(ptr, cur_slot, Align::EIGHT);
        let cur = self.ptrtoint(cur_p, isize);
        // SysV: 8-byte slots, align clamped to [8,16]. wasm (BasicCABI):
        // 4-byte slots at the arg's natural alignment; the indirect case
        // reads a wasm32 pointer from a 4-byte slot.
        let (a_eff, sz) = if wasm {
            (
                if indirect { 4 } else { align.max(1) },
                if indirect {
                    4
                } else {
                    crate::types::align_to(size, 4)
                },
            )
        } else {
            (align.clamp(8, 16), size.max(8).next_multiple_of(8))
        };
        let a1 = self.const_usize(a_eff - 1);
        let mask = self.const_usize(!(a_eff - 1));
        let cur_a1 = self.add(cur, a1);
        let aligned = self.and(cur_a1, mask);
        let p = self.inttoptr(aligned, ptr);
        let v = if indirect {
            let rp = self.load(ptr, p, Align::from_bytes(4).unwrap());
            self.load(ty, rp, Align::from_bytes(align.max(4)).unwrap())
        } else {
            self.load(ty, p, Align::from_bytes(align).unwrap())
        };
        let sz = self.const_usize(sz);
        let next = self.add(aligned, sz);
        let next = self.inttoptr(next, ptr);
        self.store(next, cur_slot, Align::EIGHT);
        v
    }

    fn extract_element(&mut self, vec: Value, idx: Value) -> Value {
        self.mk(|c| ExtractElementOp::new(c, vec, idx))
    }
    fn vector_splat(&mut self, num_elts: usize, elt: Value) -> Value {
        let ty = self.type_vector(self.val_ty(elt), num_elts as u64);
        if self.native(ty) {
            return self.intrinsic("pliron.vsplat", ty, &[elt]);
        }
        let mut v = self.const_undef(ty);
        for i in 0..num_elts {
            let idx = self.const_i32(i as i32);
            v = self.mk(|c| InsertElementOp::new(c, v, elt, idx));
        }
        v
    }
    fn extract_value(&mut self, agg: Value, idx: u64) -> Value {
        self.mk(|c| ExtractValueOp::new(c, agg, vec![idx as u32]).unwrap())
    }
    fn insert_value(&mut self, agg: Value, elt: Value, idx: u64) -> Value {
        self.mk(|c| InsertValueOp::new(c, agg, elt, vec![idx as u32]))
    }

    fn set_personality_fn(&mut self, _personality: Ptr<Operation>) {}
    fn cleanup_landing_pad(&mut self, _pers_fn: Ptr<Operation>) -> (Value, Value) {
        let ptr = self.type_ptr();
        let exn = self.intrinsic("pliron.eh.exn", ptr, &[]);
        (exn, self.const_i32(0))
    }
    fn filter_landing_pad(&mut self, pers_fn: Ptr<Operation>) {
        self.cleanup_landing_pad(pers_fn);
    }
    fn resume(&mut self, exn0: Value, _exn1: Value) {
        let void = self.type_void();
        self.call_sym("_Unwind_Resume", void, &[exn0]);
        // Declared noreturn by every unwinder (libgcc, libunwind).
        {
            let mut st = self.st.borrow_mut();
            if let Some(p) = st.last_call {
                st.calls.get_mut(p).unwrap().noret = true;
            }
        }
        self.unreachable();
    }
    // Wasm funclets map onto our emulated EH (see wasm.rs): an unwind in
    // flight sets the `__pliron_eh` flag+exception words; landing pads read
    // the exception through `pliron.eh.exn`, which also clears the flag.
    fn cleanup_pad(&mut self, _parent: Option<Value>, _args: &[Value]) -> Value {
        let ptr = self.type_ptr();
        self.intrinsic("pliron.eh.exn", ptr, &[])
    }
    fn cleanup_ret(&mut self, _funclet: &Value, unwind: Option<Ptr<BasicBlock>>) {
        match unwind {
            Some(bb) => {
                self.br(bb);
            }
            None => {
                let void = self.type_void();
                self.intrinsic("pliron.eh.rethrow", void, &[]);
                self.unreachable();
            }
        }
    }
    fn catch_pad(&mut self, _parent: Value, _args: &[Value]) -> Value {
        let ptr = self.type_ptr();
        self.intrinsic("pliron.eh.exn", ptr, &[])
    }
    fn catch_switch(
        &mut self,
        _parent: Option<Value>,
        _unwind: Option<Ptr<BasicBlock>>,
        handlers: &[Ptr<BasicBlock>],
    ) -> Value {
        // All our handlers are catch-all (`catch (...)`), so a switch always
        // takes its first handler.
        let v = self.const_i32(0);
        self.br(handlers[0]);
        v
    }
    fn get_funclet_cleanuppad(&self, funclet: &Value) -> Value {
        *funclet
    }

    // r[impl front.ir.atomics]
    fn atomic_cmpxchg(
        &mut self,
        dst: Value,
        cmp: Value,
        src: Value,
        order: AtomicOrdering,
        failure_order: AtomicOrdering,
        _weak: bool,
    ) -> (Value, Value) {
        let r = self.mk(|c| {
            AtomicCmpxchgOp::new(
                c,
                dst,
                cmp,
                src,
                ord(order),
                ord(failure_order),
                SyncScopeAttr::System,
            )
        });
        (self.extract_value(r, 0), self.extract_value(r, 1))
    }

    fn atomic_rmw(
        &mut self,
        op: AtomicRmwBinOp,
        dst: Value,
        src: Value,
        order: AtomicOrdering,
        _ret_ptr: bool,
    ) -> Value {
        use pliron_llvm::attributes::AtomicRmwKindAttr as K;
        let kind = match op {
            AtomicRmwBinOp::AtomicXchg => K::Xchg,
            AtomicRmwBinOp::AtomicAdd => K::Add,
            AtomicRmwBinOp::AtomicSub => K::Sub,
            AtomicRmwBinOp::AtomicAnd => K::And,
            AtomicRmwBinOp::AtomicNand => K::Nand,
            AtomicRmwBinOp::AtomicOr => K::Or,
            AtomicRmwBinOp::AtomicXor => K::Xor,
            AtomicRmwBinOp::AtomicMax => K::Max,
            AtomicRmwBinOp::AtomicMin => K::Min,
            AtomicRmwBinOp::AtomicUMax => K::UMax,
            AtomicRmwBinOp::AtomicUMin => K::UMin,
        };
        let p = {
            let mut c = self.cx.pctx.borrow_mut();
            AtomicRmwOp::new(
                &mut c,
                dst,
                src,
                kind.clone(),
                ord(order),
                SyncScopeAttr::System,
            )
            .get_operation()
        };
        self.st.borrow_mut().rmw.insert(p, kind);
        self.push(p).unwrap()
    }

    fn atomic_fence(&mut self, order: AtomicOrdering, scope: SynchronizationScope) {
        let s = match scope {
            SynchronizationScope::SingleThread => SyncScopeAttr::SingleThread,
            SynchronizationScope::CrossThread => SyncScopeAttr::System,
        };
        self.mk_op(|c| FenceOp::new(c, ord(order), s));
    }

    fn set_invariant_load(&mut self, load: Value) {
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "invariant.load {load:?}")
            };
        }
        if let Some(op) = load.defining_op() {
            self.st.borrow_mut().invariant.insert(op);
        }
    }
    // StorageLive/Dead reach us as lifetime markers; slotmerge consumes them
    // for exact stack-slot intervals (they emit no machine code).
    // r[impl front.ir.lifetime]
    fn lifetime_start(&mut self, ptr: Value, size: Size) {
        let n = self.const_usize(size.bytes());
        self.intrinsic("llvm.lifetime.start", self.type_void(), &[n, ptr]);
    }
    fn lifetime_end(&mut self, ptr: Value, size: Size) {
        let n = self.const_usize(size.bytes());
        self.intrinsic("llvm.lifetime.end", self.type_void(), &[n, ptr]);
    }

    fn call(
        &mut self,
        llty: TypeHandle,
        _fn_attrs: Option<&rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs>,
        fn_abi: Option<&FnAbi<'tcx, Ty<'tcx>>>,
        llfn: Value,
        return_slot: ReturnSlot<Value>,
        args: &[Value],
        _funclet: Option<&Value>,
        instance: Option<Instance<'tcx>>,
    ) -> Value {
        if let (Some(i), Some(abi)) = (instance, fn_abi)
            && matches!(i.def, ty::InstanceKind::Virtual(..))
            && crate::devirt::enabled()
            && let Some(r) =
                self.devirt_call(llty, abi, llfn, return_slot, args, _funclet, i, None)
        {
            return r;
        }
        let mut full = Vec::with_capacity(args.len() + 1);
        if let ReturnSlot::Indirect(p) = return_slot {
            full.push(p);
        }
        full.extend_from_slice(args);
        let exts = fn_abi.map(crate::type_of::exts_of).unwrap_or_default();
        let v = self.call_raw(llty, llfn, &full, exts);
        // Profile builds: mark the call for indirect-call promotion
        // (`pliron_ir_opt::devirt`): every virtual call, and with
        // `PLIRON_DEVIRT_FNPTR=1` every call through a fn pointer.
        if fn_abi.is_some()
            && pliron_ir_opt::devirt::icp_on()
            && match instance {
                Some(i) => matches!(i.def, ty::InstanceKind::Virtual(..)),
                None => crate::env_is("PLIRON_DEVIRT_FNPTR", "1"),
            }
        {
            let what = match instance {
                Some(i) if pliron_cfg::remarks_on() => {
                    ty::print::with_no_trimmed_paths!(self.tcx.def_path_str(i.def_id()))
                }
                None if pliron_cfg::remarks_on() => "fn pointer".to_string(),
                _ => String::new(),
            };
            let mut st = self.st.borrow_mut();
            if let Some(op) = st.last_call
                && st.calls.get(op).is_some_and(|c| c.callee.is_none())
            {
                st.icall_sites.insert(op, what);
            }
        }
        // `foreign` callees get variadic args via the real C ABI: extern items,
        // and `#[naked]` definitions, whose hand-written asm reads the native
        // varargs convention (register save area) rather than our buffer.
        let (foreign, cc) = match instance {
            Some(i)
                if fn_abi.is_some_and(|a| a.c_variadic)
                    && matches!(i.def, rustc_middle::ty::InstanceKind::Item(_)) =>
            {
                let foreign = self.tcx.is_foreign_item(i.def_id())
                    || self.tcx.codegen_fn_attrs(i.def_id()).flags.contains(
                        rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags::NAKED,
                    );
                let cc = match self.tcx.fn_sig(i.def_id()).skip_binder().abi() {
                    rustc_abi::ExternAbi::Win64 { .. } => {
                        Some(cranelift_codegen::isa::CallConv::WindowsFastcall)
                    }
                    _ => None,
                };
                (foreign, cc)
            }
            _ => (false, None),
        };
        // `extern "tail"` calls — including indirect ones through tail fn
        // pointers, where the callee is unknown — use Cranelift's tail CC.
        let cc = cc.or_else(|| {
            fn_abi
                .is_some_and(|a| a.conv == rustc_abi::CanonAbi::RustTail)
                .then_some(cranelift_codegen::isa::CallConv::Tail)
        });
        // Per-operand `captures(none)` deduced from the callee's MIR — the
        // same `DeducedParamAttrs` data rustc applies to `PassMode::Indirect`
        // params for LLVM. It is only sound for by-value (Indirect) params:
        // the analysis ignores `*_k` uses and `move`/`copy` of the param
        // value, so for `&mut`/`&` (Direct) params a function that returns
        // or stores the pointer reports `captures_none` anyway. A pointer
        // the callee can't retain is a bounded use, not a function-end
        // escape, for slotmerge. Walk `fn_abi.args` in operand order
        // (Ignore = 0, Pair and unsized-indirect = 2, Cast = pad + 1,
        // else 1); `full[0]` is the sret pointer when the return is indirect.
        let deduced: &[rustc_middle::middle::deduced_param_attrs::DeducedParamAttrs] =
            match instance {
                Some(i)
                    if matches!(i.def, ty::InstanceKind::Item(_))
                        && fn_abi.is_some_and(|a| a.conv.is_rustic_abi()) =>
                {
                    self.tcx.deduced_param_attrs(i.def_id())
                }
                _ => &[],
            };
        let env = ty::TypingEnv::fully_monomorphized();
        let mut nc = vec![false; full.len()];
        let mut exts = vec![(0u64, 0u64); full.len()];
        let mut nals = vec![false; full.len()];
        let mut ros = vec![false; full.len()];
        let mut roas = vec![false; full.len()];
        let (mut any_nc, mut any_ex, mut any_nal, mut any_ro, mut any_roa) =
            (false, false, false, false, false);
        let mut sret_cap = false;
        if let Some(abi) = fn_abi {
            use rustc_target::callconv::PassMode;
            let mut j = usize::from(return_slot.is_indirect());
            // The sret out-pointer's reachable range is the return layout —
            // what LLVM's `sret` attr encodes (dereferenceable size/align).
            if return_slot.is_indirect() {
                let e = (
                    abi.ret.layout.size.bytes(),
                    abi.ret.layout.align.abi.bytes(),
                );
                exts[0] = e;
                any_ex |= e.0 > 0;
                // `deduced[0]` is the return place: a non-captured sret
                // pointer is a bounded write into the caller's slot, so
                // slotprom can sync fields around the call rather than
                // pinning the out-buffer to memory. It must NOT join
                // `nocap`: SROA's copyable_arg reads a nocap mark as "a
                // fresh copy is unobservable" and would hand the callee a
                // copy of the out-buffer — the return never lands.
                sret_cap = deduced
                    .get(0)
                    .is_some_and(|d| d.captures_none(self.tcx, env, abi.ret.layout.ty));
            }
            // A drop-glue call (`core::ptr::drop_in_place`/`drop_glue`)
            // takes its object by `*mut T`: a raw pointer, so `ext` below
            // stays empty (pointee_size is deliberately zero for raw
            // pointers — `slice.as_mut_ptr()` may legally cover the whole
            // buffer). The dropped type is the instance's generic arg,
            // and its layout is exactly the range the glue may reach —
            // hand it to `arg_extent` so SROA pins just it instead of
            // Escape-copying the operand's whole alloca.
            let drop_ext = match instance.map(|i| i.def) {
                Some(ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, ty))) => ty,
                _ => None,
            }
                .and_then(|ty| {
                    let l = self.cx.layout_of(ty);
                    l.is_sized().then(|| (l.size.bytes(), l.align.abi.bytes()))
                });
            for (ai, a) in abi.args.iter().enumerate() {
                let n = match &a.mode {
                    PassMode::Ignore => 0,
                    PassMode::Pair(..) => 2,
                    PassMode::Indirect { .. } => 1,
                    PassMode::IndirectUnsized { .. } => 2,
                    PassMode::Cast { pad_i32_count, .. } => usize::from(*pad_i32_count) + 1,
                    PassMode::Direct(_) => 1,
                };
                let cap = matches!(a.mode, PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. })
                    && deduced
                        .get(ai + 1)
                        .is_some_and(|d| d.captures_none(self.tcx, env, a.layout.ty));
                // A by-value (Indirect, Rust ABI) param the callee never
                // writes through — what LLVM gets as `readonly`. memcpyopt
                // may then pass the caller's local itself instead of the
                // argument copy (`PLIRON_BYVALHOME`).
                let ro = matches!(a.mode, PassMode::Indirect { mode: rustc_target::callconv::IndirectMode::Pointer, .. })
                    && deduced
                        .get(ai + 1)
                        .is_some_and(|d| d.read_only(self.tcx, env, a.layout.ty));
                // `readonly` from the param's own attrs — rustc stamps it
                // on frozen `&T` (`PointerKind::SharedRef`, together with
                // `noalias` and `captures_readonly`) and inserts it into
                // Indirect attrs from `deduced`. A `&T` operand marked here
                // is a bounded read of the pointee for memcpyopt's tmp
                // cone (`&mut T` is writable; `&Cell<T>` never freezes).
                let roa: &[bool] = match &a.mode {
                    PassMode::Direct(attrs)
                    | PassMode::Indirect { attrs, .. }
                    | PassMode::IndirectUnsized { attrs, .. } => &[attrs
                        .regular
                        .contains(rustc_target::callconv::ArgAttribute::ReadOnly)],
                    PassMode::Pair(a0, a1) => &[
                        a0.regular
                            .contains(rustc_target::callconv::ArgAttribute::ReadOnly),
                        a1.regular
                            .contains(rustc_target::callconv::ArgAttribute::ReadOnly),
                    ],
                    _ => &[],
                };
                // The `(size, align)` range the callee may legally reach
                // through this operand: a ref's pointee layout, or the
                // whole arg for Indirect. Raw pointers are excluded —
                // `slice.as_mut_ptr()` legally covers the whole buffer,
                // not `size_of::<u8>()`. SROA pins just this range of a
                // caller alloca, keeping the arg pointer's alignment.
                //
                // For `Direct` args rustc already computes `pointee_size`/
                // `pointee_align` — what LLVM's `dereferenceable` gets —
                // which also covers niche-wrapped refs (`Option<&mut T>`)
                // and scalar-ABI'd single-pointer structs like
                // `{&RandomState}` closure envs. Raw pointers and plain
                // scalars keep `Size(0)` and are filtered out.
                let ext = match &a.mode {
                    PassMode::Indirect { .. } => {
                        Some((a.layout.size.bytes(), a.layout.align.abi.bytes()))
                    }
                    PassMode::Direct(attrs) => {
                        let n = attrs.pointee_size.bytes();
                        (n > 0).then(|| (n, attrs.pointee_align.map_or(1, |a| a.bytes())))
                    }
                    _ => None,
                }
                .or((ai == 0 && a.layout.ty.is_raw_ptr())
                    .then_some(())
                    .and(drop_ext));
                // rustc's own `noalias` mark on `&mut`/`&`-frozen/Box params.
                // The borrow it carries ends when the call returns, so the
                // callee cannot legally touch the pointee through a retained
                // copy afterwards — SROA syncs pinned slices around the call.
                let na: &[bool] = match &a.mode {
                    PassMode::Direct(attrs)
                    | PassMode::Indirect { attrs, .. }
                    | PassMode::IndirectUnsized { attrs, .. } => &[attrs
                        .regular
                        .contains(rustc_target::callconv::ArgAttribute::NoAlias)],
                    PassMode::Pair(a0, a1) => &[
                        a0.regular
                            .contains(rustc_target::callconv::ArgAttribute::NoAlias),
                        a1.regular
                            .contains(rustc_target::callconv::ArgAttribute::NoAlias),
                    ],
                    _ => &[],
                };
                for k in 0..n {
                    if j + k >= full.len() {
                        break;
                    }
                    if cap {
                        nc[j + k] = true;
                    }
                    if let Some(e) = ext {
                        exts[j + k] = e;
                    }
                    if na.get(k).copied().unwrap_or(false) {
                        nals[j + k] = true;
                    }
                    if ro {
                        ros[j + k] = true;
                    }
                    if roa.get(k).copied().unwrap_or(false) {
                        roas[j + k] = true;
                    }
                }
                any_nc |= cap;
                any_ex |= ext.is_some_and(|e| e.0 > 0);
                any_nal |= na.iter().any(|b| *b);
                any_ro |= ro;
                any_roa |= roa.iter().any(|b| *b);
                j += n;
            }
        }
        let lc = self.st.borrow().last_call;
        if let Some(p) = lc {
            let mut st = self.st.borrow_mut();
            let info = st.calls.get_mut(p).unwrap();
            info.foreign = foreign;
            info.cc = cc;
            info.nocap = any_nc.then(|| nc.into_boxed_slice());
            info.sret_nocap = sret_cap;
            info.arg_extent = any_ex.then(|| exts.into_boxed_slice());
            info.arg_noalias = any_nal.then(|| nals.into_boxed_slice());
            info.arg_byval_ro = any_ro.then(|| ros.into_boxed_slice());
            info.arg_ro = any_roa.then(|| roas.into_boxed_slice());
            // rustc's `noreturn` (rustc_codegen_llvm `apply_attrs_llfn`): the
            // return layout is uninhabited, so the call cannot come back.
            info.noret = fn_abi.is_some_and(|a| a.ret.layout.is_uninhabited());
        }
        v
    }

    fn tail_call(
        &mut self,
        llty: TypeHandle,
        fn_attrs: Option<&rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs>,
        fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
        llfn: Value,
        return_slot: ReturnSlot<Value>,
        args: &[Value],
        funclet: Option<&Value>,
        instance: Option<Instance<'tcx>>,
    ) {
        let r = self.call(
            llty,
            fn_attrs,
            Some(fn_abi),
            llfn,
            return_slot,
            args,
            funclet,
            // A virtual `become` stays one indirect tail call (`call` reads
            // the instance only for `Item` callees; `Virtual` would let
            // `PLIRON_DEVIRT` split it).
            instance.filter(|i| !matches!(i.def, ty::InstanceKind::Virtual(..))),
        );
        // `become`: mark the call as a tail call; the following Return op is
        // skipped by the terminator logic once `return_call` is emitted.
        let lc = self.st.borrow().last_call;
        if let Some(p) = lc {
            let mut st = self.st.borrow_mut();
            st.calls.get_mut(p).unwrap().tail = true;
            st.icall_sites.remove(p);
        }
        match self.kind(llty) {
            TyK::Func(ret, ..) if matches!(self.kind(ret), TyK::Void) => self.ret_void(),
            _ => self.ret(r),
        }
    }

    fn apply_attrs_to_cleanup_callsite(&mut self, _llret: Value) {}
}

impl<'a, 'tcx> AbiBuilderMethods for Builder<'a, 'tcx> {
    fn get_param(&mut self, index: usize) -> Value {
        let f = self.parent_fn();
        let ctx = self.cx.pctx.borrow();
        let entry = Operation::get_op::<FuncOp>(f, &ctx)
            .unwrap()
            .get_entry_block(&ctx)
            .unwrap();
        entry.deref(&ctx).get_argument(&ctx, index)
    }
}

impl<'a, 'tcx> ArgAbiBuilderMethods<'tcx> for Builder<'a, 'tcx> {
    fn store_fn_arg(
        &mut self,
        arg_abi: &rustc_target::callconv::ArgAbi<'tcx, Ty<'tcx>>,
        idx: &mut usize,
        dst: PlaceRef<'tcx, Value>,
    ) {
        use rustc_target::callconv::PassMode;
        let mut next = |bx: &mut Self| {
            let v = bx.get_param(*idx);
            *idx += 1;
            v
        };
        match &arg_abi.mode {
            PassMode::Ignore => {}
            PassMode::Pair(..) => {
                let a = next(self);
                let b = next(self);
                OperandValue::Pair(a, b).store(self, dst);
            }
            PassMode::IndirectUnsized { .. } => {
                let a = next(self);
                let b = next(self);
                OperandValue::Ref(rustc_codegen_ssa::mir::place::PlaceValue {
                    llval: a,
                    llextra: Some(b),
                    align: arg_abi.layout.align.abi,
                })
                .store(self, dst);
            }
            PassMode::Direct(_)
            | PassMode::Indirect { .. }
            | PassMode::Cast { .. } => {
                if let PassMode::Cast { pad_i32_count, .. } = arg_abi.mode {
                    for _ in 0..pad_i32_count {
                        next(self);
                    }
                }
                let v = next(self);
                self.store_arg(arg_abi, v, dst);
            }
        }
    }

    fn store_arg(
        &mut self,
        arg_abi: &rustc_target::callconv::ArgAbi<'tcx, Ty<'tcx>>,
        val: Value,
        dst: PlaceRef<'tcx, Value>,
    ) {
        use rustc_target::callconv::PassMode;
        match &arg_abi.mode {
            PassMode::Ignore => {}
            PassMode::Indirect { .. } => {
                let place = PlaceRef::new_sized(val, arg_abi.layout);
                OperandValue::Ref(place.val).store(self, dst);
            }
            PassMode::Cast { cast, .. } => {
                // The cast type may be larger than the Rust type; go through a scratch slot.
                let size = arg_abi.layout.size.max(cast.size(self));
                let align = arg_abi.layout.align.abi.max(cast.align(self));
                let scratch = self.alloca(size, align);
                self.store(val, scratch, align);
                let sz = self.const_usize(arg_abi.layout.size.bytes());
                self.memcpy(
                    dst.val.llval,
                    dst.val.align,
                    scratch,
                    align,
                    sz,
                    MemFlags::empty(),
                    None,
                );
            }
            _ => {
                OperandRef::from_immediate_or_packed_pair(self, val, arg_abi.layout)
                    .val
                    .store(self, dst);
            }
        }
    }
}

impl<'a, 'tcx> CoverageInfoBuilderMethods<'tcx> for Builder<'a, 'tcx> {
    // r[impl front.ignored]
    fn add_coverage(
        &mut self,
        _instance: Instance<'tcx>,
        _kind: &rustc_middle::mir::coverage::CoverageKind,
    ) {
    }
}

impl<'a, 'tcx> DebugInfoBuilderMethods<'tcx> for Builder<'a, 'tcx> {
    fn dbg_scope_fn(
        &mut self,
        instance: Instance<'tcx>,
        _fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
        llfn: Option<Ptr<Operation>>,
    ) -> u32 {
        self.cx.dbg_scope_fn(instance, llfn.is_some())
    }
    fn dbg_create_lexical_block(&mut self, _pos: rustc_span::BytePos, parent: u32) -> u32 {
        self.cx.dbg_block(parent)
    }
    fn dbg_location_clone_with_discriminator(&mut self, loc: u32, _d: u32) -> Option<u32> {
        Some(loc)
    }
    fn dbg_loc(&mut self, scope: u32, inlined_at: Option<u32>, span: Span) -> u32 {
        self.cx.dbg_loc(scope, inlined_at, span)
    }
    fn extend_scope_to_file(&mut self, scope: u32, _file: &rustc_span::SourceFile) -> u32 {
        scope
    }
    fn create_dbg_var(
        &mut self,
        name: rustc_span::Symbol,
        ty: Ty<'tcx>,
        scope: u32,
        kind: rustc_codegen_ssa::mir::debuginfo::VariableKind,
        span: Span,
    ) -> u32 {
        self.cx.dbg_var(name, ty, scope, kind, span)
    }
    fn dbg_var_addr(
        &mut self,
        dbg_var: u32,
        dbg_loc: u32,
        variable_alloca: Value,
        direct_offset: Size,
        indirect_offsets: &[Size],
        fragment: &Option<std::ops::Range<Size>>,
    ) {
        self.cx.dbg_declare(dbg_var, dbg_loc, variable_alloca, direct_offset, indirect_offsets, fragment)
    }
    fn dbg_var_value(
        &mut self,
        _dbg_var: u32,
        _dbg_loc: u32,
        _value: Value,
        _direct_offset: Size,
        _indirect_offsets: &[Size],
        _fragment: &Option<std::ops::Range<Size>>,
    ) {
    }
    fn set_dbg_loc(&mut self, dbg_loc: u32) {
        self.cx.dbg_cur.set(dbg_loc);
    }
    fn clear_dbg_loc(&mut self) {
        self.cx.dbg_cur.set(0);
    }
    fn insert_reference_to_gdb_debug_scripts_section_global(&mut self) {}
    fn set_var_name(&mut self, _value: Value, _name: &str) {}
}

impl<'a, 'tcx> AsmBuilderMethods<'tcx> for Builder<'a, 'tcx> {
    fn codegen_inline_asm(
        &mut self,
        template: &[rustc_ast::InlineAsmTemplatePiece],
        operands: &[InlineAsmOperandRef<'tcx, Self>],
        options: rustc_ast::InlineAsmOptions,
        line_spans: &[Span],
        instance: Instance<'_>,
        dest: Option<Ptr<BasicBlock>>,
        _catch_funclet: Option<(Ptr<BasicBlock>, Option<&Value>)>,
    ) {
        self.inline_asm(template, operands, options, line_spans, instance, dest)
    }
}

impl<'a, 'tcx> StaticBuilderMethods for Builder<'a, 'tcx> {
    fn get_static(&mut self, def_id: rustc_hir::def_id::DefId) -> Value {
        self.cx.get_static_addr(def_id)
    }
}

/// The platform `va_list` shape (core's `VaListInner` for the target), as
/// `va_start` initializes it and `va_arg` finds the stack cursor in it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VaKind {
    /// x86-64 SysV `__va_list_tag`; cursor `overflow_arg_area` at +8.
    SysV,
    /// AAPCS64 `va_list`; cursor `__stack` at +0.
    Aapcs64,
    /// A bare pointer that is itself the cursor.
    Ptr,
}

pub(crate) fn va_kind(tcx: rustc_middle::ty::TyCtxt<'_>) -> VaKind {
    let t = &tcx.sess.target;
    use rustc_target::spec::{Arch, Os};
    let plain = !t.is_like_windows && t.os != Os::Uefi;
    match t.arch {
        Arch::X86_64 if plain => VaKind::SysV,
        Arch::AArch64 if plain && !t.is_like_darwin => VaKind::Aapcs64,
        _ => VaKind::Ptr,
    }
}
