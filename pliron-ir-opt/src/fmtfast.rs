//! Constant-template `core::fmt::write` fast paths (`PLIRON_FMTFAST`).
//!
//! rustc's byte-encoded format templates reach this backend as constant
//! bytes, but `core::fmt::write` itself is an out-of-line core-library
//! function: without LTO its loop cannot see that the template is constant.
//! The very common `write!(w, "{s}")` shape is therefore a runtime decode
//! plus an indirect formatting callback just to append one `&str`. A default
//! placeholder (`C0`) whose formatter is `<&str as Display>::fmt` is exactly
//! a `write_str` of the captured string, and template literals are already
//! `write_str` calls too. The odd low-bit `Arguments` encoding is the same
//! single static write. Rewrite those pieces to the vtable's `write_str`
//! entry directly.
//!
//! The rewrite is deliberately narrow: no formatting options, no counts,
//! only formatter symbols mangled as core's `&str` Display implementation,
//! and only argument memory with one provably dominating initializer for
//! each pointer-sized slot. A one-piece template keeps exact error and
//! unwinding behavior. A multi-piece template is rewritten only for a
//! `write_str` method proven to return `Ok` on every return (alloc's
//! `String` is the important case) and only at a non-invoke call site, so
//! reordering or short-circuiting cannot change what an error or an unwind
//! observes. Everything else keeps the original `core::fmt::write` call.

use pliron::builtin::op_interfaces::{CallOpCallable, CallOpInterface};
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::location::Located;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed, TypedHandle};
use pliron::value::Value;
use pliron_llvm::op_interfaces::AlignableOpInterface;
use pliron_llvm::ops::{
    AShrOp, AddOp, AllocaOp, AndOp, BitcastOp, CallOp, CondBrOp, ConstantOp, FreezeOp,
    GetElementPtrOp, IntToPtrOp, LShrOp, LoadOp, MulOp, OrOp, PtrToIntOp, ReturnOp, SExtOp,
    SelectOp, ShlOp, StoreOp, SubOp, SwitchOp, TruncOp, XorOp, ZExtOp,
};
use pliron_llvm::types::{FuncType, PointerType};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::constload::{ImageCache, sym_off};
use crate::inline::{blocks_iter, direct_callee, ops_into};
use crate::state::{CallInfo, ConstVal, Exts, State};
use crate::types::{TyK, classify, size_align};

thread_local! {
    static TEST_FMTFAST_EXT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn fmtfast_ext() -> bool {
    TEST_FMTFAST_EXT
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_FMTFAST_EXT", "1"))
}

/// Override `PLIRON_FMTFAST_EXT` on the current thread for `f` (tests).
pub fn with_fmtfast_ext_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FMTFAST_EXT.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_FMTFAST_EXT.with(|c| c.replace(Some(on))));
    f()
}

fn is_fmt_write(sym: &str) -> bool {
    sym.contains("4core3fmt5write")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StrFmt {
    /// `<&str as Display>::fmt`: `value` points to `(data, len)`.
    RefStr,
    /// `<&&str as Display>::fmt`: `value` points to a pointer to `(data, len)`.
    RefRefStr,
}

fn classify_display_str(sym: &str, ext: bool) -> Option<StrFmt> {
    // `_RNvXs1i_NtNt..._4core3fmtReNtB6_7Display3fmt...`: `Re` is `&str`.
    // The exact impl method is still recognizable when the instantiation is
    // a cross-CGU copy with the crate discriminator/path prefix around it.
    if sym.contains("4core3fmtReNtB6_7Display3fmt") {
        return Some(StrFmt::RefStr);
    }
    if ext && sym.contains("4core3fmtRReNtB") && sym.contains("7Display3fmt") {
        return Some(StrFmt::RefRefStr);
    }
    None
}

fn width_of(ctx: &Context, st: &State, ty: TypeHandle) -> Option<u32> {
    match classify(ctx, ty) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        TyK::Ptr => Some(st.target.ptr_bits),
        _ => None,
    }
}

fn mask(w: u32) -> u128 {
    if w == 128 {
        u128::MAX
    } else {
        (1u128 << w) - 1
    }
}

/// Wrapping integer value of a small constant-expression chain. This is an
/// evaluator only — unlike instcombine it deliberately looks through the
/// casts and shifts rustc leaves in the `Arguments::from_str` niche encoding
/// after the `write_fmt` shim is inlined.
fn const_bits_deep(ctx: &Context, st: &State, v: Value, depth: u32) -> Option<u128> {
    if depth > 16 {
        return None;
    }
    let w = width_of(ctx, st, v.get_type(ctx))?;
    let m = mask(w);
    if let Some(cv) = st.consts.get(v) {
        return match cv {
            ConstVal::Bits(b) => Some(*b & m),
            ConstVal::Zero => Some(0),
            _ => None,
        };
    }
    let op = v.defining_op()?;
    if let Some(c) = Operation::get_op::<ConstantOp>(op, ctx) {
        let a = c.get_value(ctx).as_any();
        if let Some(i) = a.downcast_ref::<pliron::builtin::attributes::IntegerAttr>() {
            return Some(i.value().to_u128() & m);
        }
    }
    let args: Vec<Value> = op.deref(ctx).operands(ctx).collect();
    let one = |v: Value| const_bits_deep(ctx, st, v, depth + 1);
    let out = if Operation::is_op::<IntToPtrOp>(op, ctx)
        || Operation::is_op::<PtrToIntOp>(op, ctx)
        || Operation::is_op::<ZExtOp>(op, ctx)
        || Operation::is_op::<TruncOp>(op, ctx)
        || Operation::is_op::<BitcastOp>(op, ctx)
        || Operation::is_op::<FreezeOp>(op, ctx)
    {
        let [a] = args.as_slice() else { return None };
        one(*a)?
    } else if Operation::is_op::<SExtOp>(op, ctx) {
        let [a] = args.as_slice() else { return None };
        let x = one(*a)?;
        let Some(iw) = width_of(ctx, st, a.get_type(ctx)) else {
            return None;
        };
        (((x & mask(iw)) << (128 - iw)) as i128 >> (128 - iw)) as u128
    } else {
        let [a, b] = args.as_slice() else { return None };
        let (x, y) = (one(*a)?, one(*b)?);
        if Operation::is_op::<OrOp>(op, ctx) {
            x | y
        } else if Operation::is_op::<AndOp>(op, ctx) {
            x & y
        } else if Operation::is_op::<XorOp>(op, ctx) {
            x ^ y
        } else if Operation::is_op::<AddOp>(op, ctx) {
            x.wrapping_add(y)
        } else if Operation::is_op::<SubOp>(op, ctx) {
            x.wrapping_sub(y)
        } else if Operation::is_op::<MulOp>(op, ctx) {
            x.wrapping_mul(y)
        } else if Operation::is_op::<ShlOp>(op, ctx) {
            if y >= w as u128 {
                return None;
            };
            x.wrapping_shl(y as u32)
        } else if Operation::is_op::<LShrOp>(op, ctx) {
            if y >= w as u128 {
                return None;
            };
            (x & m).wrapping_shr(y as u32)
        } else if Operation::is_op::<AShrOp>(op, ctx) {
            if y >= w as u128 {
                return None;
            };
            let sx = ((x & m) << (128 - w)) as i128 >> (128 - w);
            (sx.wrapping_shr(y as u32)) as u128
        } else {
            return None;
        }
    };
    Some(out & m)
}

/// Sign-extended integer value of `const_bits_deep`, matching `sroa::const_int`.
fn const_int_deep(ctx: &Context, st: &State, v: Value) -> Option<i128> {
    let w = width_of(ctx, st, v.get_type(ctx))?;
    let b = const_bits_deep(ctx, st, v, 0)?;
    Some(if w < 128 && (b >> (w - 1)) & 1 == 1 {
        (b | (!0u128 << w)) as i128
    } else {
        b as i128
    })
}

/// `sroa::gep_offset` with the small deep constant evaluator. The format
/// encoding often survives as `or`/`shl`/`inttoptr` arithmetic rather than
/// one side-table constant, and byte offsets into the argument array come
/// from the same shape before instcombine finishes with them.
fn gep_offset_deep(ctx: &Context, st: &State, op: Ptr<Operation>) -> Option<i64> {
    use pliron_llvm::ops::GepIndex;
    use pliron_llvm::ops::GetElementPtrOp;
    let gep = Operation::get_op::<GetElementPtrOp>(op, ctx)?;
    let mut cur = gep.src_elem_type(ctx);
    let mut off: i64 = 0;
    for (k, idx) in gep.indices(ctx).iter().enumerate() {
        let c = match idx {
            GepIndex::Constant(c) => *c as i128,
            GepIndex::Value(v) => const_int_deep(ctx, st, *v)?,
        } as i64;
        if k == 0 {
            off = off.wrapping_add(c.wrapping_mul(size_align(ctx, cur).0 as i64));
            continue;
        }
        match classify(ctx, cur) {
            TyK::Struct(fs, packed) => {
                let offs = crate::types::struct_offsets(ctx, &fs, packed).0;
                off += *offs.get(c as usize)? as i64;
                cur = fs[c as usize];
            }
            TyK::Array(e, _) | TyK::Vector(e, _) => {
                cur = e;
                off = off.wrapping_add(c.wrapping_mul(size_align(ctx, e).0 as i64));
            }
            _ => return None,
        }
    }
    Some(off)
}

/// Resolve a pointer through constant-offset GEPs to its root alloca.
fn alloca_root(ctx: &Context, st: &State, p: Value) -> Option<(Value, i64)> {
    if let Some(d) = p.defining_op() {
        if Operation::is_op::<AllocaOp>(d, ctx) {
            return Some((p, 0));
        }
        if Operation::is_op::<GetElementPtrOp>(d, ctx) {
            let off = gep_offset_deep(ctx, st, d)?;
            let (root, base) = alloca_root(ctx, st, d.deref(ctx).get_operand(ctx, 0))?;
            return Some((root, base + off));
        }
    }
    None
}

struct SlotWrite {
    off: i64,
    size: u64,
    value: Value,
    op: Ptr<Operation>,
}

fn overlap(a: i64, an: u64, b: i64, bn: u64) -> bool {
    let (a0, a1, b0, b1) = (
        a as i128,
        a as i128 + an as i128,
        b as i128,
        b as i128 + bn as i128,
    );
    a0 < b1 && b0 < a1
}

/// Is `op` textually inside a branch arm this proof has already ruled out?
/// The impossible arm is statically reachable in the CFG (nothing else in
/// the pipeline reasons about the fmt niche), so a use is ignorable only
/// when the arm's first block dominates it.
fn in_dead_arm(
    ctx: &Context,
    dom: &crate::domcheck::Dom,
    dead: &FxHashSet<Ptr<pliron::basic_block::BasicBlock>>,
    op: Ptr<Operation>,
) -> bool {
    !dead.is_empty()
        && op
            .deref(ctx)
            .get_parent_block()
            .is_some_and(|b| dead.iter().any(|&d| dom.dominates(d, b)))
}

/// Integer uses that cannot reconstitute or expose the argument-array
/// address. fmt's inline niche test branches on `ptrtoint(args) & 1` and
/// the dead static-string arm then shifts/stores that integer in inlined
/// fast-path code. Those uses are impossible for a real `rt::Argument`
/// array (`repr(align(2))`), so operations dominated by the dead arm do not
/// reject the proof. Any live-path `inttoptr`, escaping store, call, or
/// unanalyzed use does.
fn int_uses_observed(
    ctx: &Context,
    st: &State,
    dom: &crate::domcheck::Dom,
    dead: &FxHashSet<Ptr<pliron::basic_block::BasicBlock>>,
    v: Value,
    depth: u32,
    seen: &mut FxHashSet<Value>,
) -> bool {
    if depth > 12 || !seen.insert(v) {
        return depth <= 12;
    }
    for u in v.uses_iter(ctx) {
        let op = u.user_op();
        if Operation::is_op::<CondBrOp>(op, ctx) || Operation::is_op::<SwitchOp>(op, ctx) {
            continue;
        }
        if Operation::is_op::<IntToPtrOp>(op, ctx) {
            if !in_dead_arm(ctx, dom, dead, op) {
                return false;
            }
            continue;
        }
        let arithmetic = Operation::is_op::<AndOp>(op, ctx)
            || Operation::is_op::<OrOp>(op, ctx)
            || Operation::is_op::<XorOp>(op, ctx)
            || Operation::is_op::<AddOp>(op, ctx)
            || Operation::is_op::<SubOp>(op, ctx)
            || Operation::is_op::<MulOp>(op, ctx)
            || Operation::is_op::<ShlOp>(op, ctx)
            || Operation::is_op::<LShrOp>(op, ctx)
            || Operation::is_op::<AShrOp>(op, ctx)
            || Operation::is_op::<TruncOp>(op, ctx)
            || Operation::is_op::<ZExtOp>(op, ctx)
            || Operation::is_op::<SExtOp>(op, ctx)
            || Operation::is_op::<FreezeOp>(op, ctx)
            || Operation::is_op::<SelectOp>(op, ctx)
            || Operation::is_op::<pliron_llvm::ops::ICmpOp>(op, ctx);
        if arithmetic
            && op.deref(ctx).get_num_results() == 1
            && int_uses_observed(
                ctx,
                st,
                dom,
                dead,
                op.deref(ctx).get_result(ctx, 0),
                depth + 1,
                seen,
            )
        {
            continue;
        }
        if !in_dead_arm(ctx, dom, dead, op) {
            return false;
        }
    }
    true
}

/// If `cond` is the fmt niche test on the low bit of `ptrtoint(root)`,
/// evaluate it. `rt::Argument` is `repr(align(2))`, so once `root` has been
/// shown to be real argument memory its low bit is certainly clear.
fn fmt_parity_test(ctx: &Context, st: &State, cond: Value) -> Option<(Value, bool)> {
    use pliron_llvm::attributes::ICmpPredicateAttr as P;
    let d = cond.defining_op()?;
    let ic = Operation::get_op::<pliron_llvm::ops::ICmpOp>(d, ctx)?;
    let pred = ic.predicate(ctx);
    let xs: Vec<Value> = d.deref(ctx).operands(ctx).collect();
    let [x, y] = xs.as_slice() else { return None };
    for (zv, cv, swapped) in [(*x, *y, false), (*y, *x, true)] {
        let Some(k0) = const_bits_deep(ctx, st, cv, 0) else {
            continue;
        };
        let Some(ad) = zv.defining_op() else { continue };
        if !Operation::is_op::<AndOp>(ad, ctx) {
            continue;
        }
        let aa: Vec<Value> = ad.deref(ctx).operands(ctx).collect();
        let [ax, ay] = aa.as_slice() else { continue };
        for (pv, mv) in [(*ax, *ay), (*ay, *ax)] {
            let Some(bits) = const_bits_deep(ctx, st, mv, 0) else {
                continue;
            };
            let w = width_of(ctx, st, ad.deref(ctx).get_result(ctx, 0).get_type(ctx))?;
            let m = bits & mask(w);
            if m >= 2 {
                continue;
            }
            let Some(pd) = pv.defining_op() else { continue };
            if !Operation::is_op::<PtrToIntOp>(pd, ctx) {
                continue;
            }
            let root = pd.deref(ctx).get_operand(ctx, 0);
            let kw = width_of(ctx, st, cv.get_type(ctx))?;
            let k = k0 & mask(kw);
            let (lhs, rhs) = if swapped { (k, 0) } else { (0, k) };
            let sx = |b: u128| ((b << (128 - kw)) as i128) >> (128 - kw);
            let truth = match pred {
                P::EQ => lhs == rhs,
                P::NE => lhs != rhs,
                P::ULT => lhs < rhs,
                P::ULE => lhs <= rhs,
                P::UGT => lhs > rhs,
                P::UGE => lhs >= rhs,
                P::SLT => sx(lhs) < sx(rhs),
                P::SLE => sx(lhs) <= sx(rhs),
                P::SGT => sx(lhs) > sx(rhs),
                P::SGE => sx(lhs) >= sx(rhs),
            };
            return Some((root, truth));
        }
    }
    None
}

/// Map each `rt::Argument` array root to the successor arms excluded by its
/// alignment. Computed once per function so the memory proof stays linear
/// in the IR plus the number of fmt sites.
fn fmt_dead_arms(
    ctx: &Context,
    st: &State,
    fop: Ptr<Operation>,
) -> FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>> {
    let mut out: FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>> =
        FxHashMap::default();
    for b in blocks_iter(ctx, fop) {
        let Some(term) = b.deref(ctx).get_tail() else {
            continue;
        };
        if !Operation::is_op::<CondBrOp>(term, ctx) {
            continue;
        }
        let cond = term.deref(ctx).get_operand(ctx, 0);
        let Some((root, truth)) = fmt_parity_test(ctx, st, cond) else {
            continue;
        };
        // Conditional successor zero is the true edge; the other arm is the
        // impossible one when the alignment fact decides `truth`.
        let dead = term.deref(ctx).get_successor(ctx, usize::from(truth));
        out.entry(root).or_default().insert(dead);
    }
    out
}

struct ArgMem {
    base: i64,
    writes: Vec<SlotWrite>,
}

/// Scan the bounded use cone of the `rt::Argument` array. Every write to
/// the object is recorded; any use that could carry its address to an
/// unanalyzed writer rejects the array. Loads and pure integer/pointer
/// operations are harmless observations.
fn argument_memory(
    ctx: &Context,
    st: &State,
    dom: &crate::domcheck::Dom,
    dead_arms: &FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>>,
    call: Ptr<Operation>,
    args: Value,
) -> Option<ArgMem> {
    let (root, base) = alloca_root(ctx, st, args)?;
    let mut writes = Vec::new();
    let mut work = vec![(root, 0i64)];
    let mut seen = FxHashSet::default();
    // One array's cone is normally a handful of slot stores. The constant
    // budget keeps even a pathological shared/aliased cone from making many
    // fmt sites quadratic in the function size.
    let mut budget = 1024usize;
    while let Some((p, off)) = work.pop() {
        if !seen.insert((p, off)) {
            continue;
        }
        for u in p.uses_iter(ctx) {
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let op = u.user_op();
            let idx = u.find_index(ctx);
            if op == call {
                continue;
            }
            if matches!(
                st.intrinsics.get(op).map(|s| s.as_str()),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                continue;
            }
            if Operation::is_op::<StoreOp>(op, ctx) {
                if idx != 1 {
                    // The object's address escaping as a stored value is not
                    // a bounded use; some later writer cannot be ruled out.
                    return None;
                }
                let v = op.deref(ctx).get_operand(ctx, 0);
                writes.push(SlotWrite {
                    off,
                    size: size_align(ctx, v.get_type(ctx)).0,
                    value: v,
                    op,
                });
                continue;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if idx != 0 {
                    return None;
                }
                let go = gep_offset_deep(ctx, st, op)?;
                work.push((op.deref(ctx).get_result(ctx, 0), off + go));
                continue;
            }
            // A load through the address observes memory but cannot write it.
            if Operation::is_op::<LoadOp>(op, ctx) {
                continue;
            }
            // No-op pointer expressions derive the same address; keep walking
            // those uses so a store through them is still charged here.
            if (Operation::is_op::<BitcastOp>(op, ctx) || Operation::is_op::<FreezeOp>(op, ctx))
                && op.deref(ctx).get_num_results() == 1
                && matches!(
                    classify(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)),
                    TyK::Ptr
                )
            {
                work.push((op.deref(ctx).get_result(ctx, 0), off));
                continue;
            }
            // Pointer equality is an observation. `ptrtoint` is allowed only
            // for the closed arithmetic/compare/branch cone of fmt's inline
            // alignment checks; reconstituting a pointer or leaking the integer
            // rejects the proof.
            if Operation::is_op::<pliron_llvm::ops::ICmpOp>(op, ctx) {
                continue;
            }
            if Operation::is_op::<PtrToIntOp>(op, ctx) && op.deref(ctx).get_num_results() == 1 {
                let empty = FxHashSet::default();
                let dead = dead_arms.get(&root).unwrap_or(&empty);
                if int_uses_observed(
                    ctx,
                    st,
                    dom,
                    dead,
                    op.deref(ctx).get_result(ctx, 0),
                    0,
                    &mut FxHashSet::default(),
                ) {
                    continue;
                }
            }
            return None;
        }
    }
    Some(ArgMem { base, writes })
}

/// The `(value, formatter)` pair in `rt::Argument[index]`, when every byte
/// of both pointer slots has exactly one dominating initializer.
fn argument_at(
    ctx: &Context,
    st: &State,
    dom_slot: &mut Option<crate::domcheck::Dom>,
    fop: Ptr<Operation>,
    call: Ptr<Operation>,
    mem: &ArgMem,
    index: usize,
) -> Option<(Value, Value)> {
    let ptr_b = st.target.ptr_bytes();
    let stride = ptr_b.checked_mul(2)?;
    let base = mem
        .base
        .checked_add((index as u64).checked_mul(stride)? as i64)?;
    let mut slot = |off: i64| -> Option<Value> {
        let mut exact = Vec::new();
        for w in &mem.writes {
            if !overlap(w.off, w.size, off, ptr_b) {
                continue;
            }
            if w.off == off
                && w.size == ptr_b
                && crate::domcheck::op_dominates(ctx, st, dom_slot, fop, w.op, call)
            {
                exact.push(w);
            } else {
                return None;
            }
        }
        (exact.len() == 1).then_some(exact[0].value)
    };
    let value = slot(base)?;
    let formatter = slot(base + ptr_b as i64)?;
    Some((value, formatter))
}

struct WriteStr {
    sym: String,
    ty: TypeHandle,
    ident: Identifier,
    exts: Exts,
}

/// The `write_str` entry of the constant vtable. Rust vtables are
/// `(drop, size, align, methods...)`; `write_str` is `core::fmt::Write`'s
/// first method, hence the fourth pointer-sized word.
fn write_str_method(
    ctx: &Context,
    st: &State,
    images: &mut ImageCache,
    vtable: Value,
) -> Option<WriteStr> {
    let (vsym, voff) = sym_off(ctx, st, vtable)?;
    let voff = usize::try_from(voff).ok()?;
    let slot = voff.checked_add(3 * st.target.ptr_bytes() as usize)?;
    let (wsym, woff) = images.get(ctx, st, &vsym)?.relocs.get(&slot)?.clone();
    if woff != 0 {
        return None;
    }
    let f = st.funcs.get(&wsym)?;
    let TyK::Func(res, args, false) = classify(ctx, f.ty) else {
        return None;
    };
    if args.len() != 3
        || !matches!(classify(ctx, args[0]), TyK::Ptr)
        || !matches!(classify(ctx, args[1]), TyK::Ptr)
        || !matches!(classify(ctx, args[2]), TyK::Int(w) if w == st.target.ptr_bits)
        || !matches!(classify(ctx, res), TyK::Int(1))
    {
        return None;
    }
    let ident = st.sym_to_ident.get(&wsym)?.clone();
    Some(WriteStr {
        sym: wsym,
        ty: f.ty,
        ident,
        exts: f.exts.clone(),
    })
}

#[derive(Clone, Copy, Debug)]
enum Piece {
    /// Byte offset and length in the template object.
    Literal { off: u64, len: u64 },
    /// Default-formatting placeholder consuming this `rt::Argument` index.
    Str { index: usize },
}

/// Decode the literal/default-placeholder prefix language this pass can
/// reproduce. The encoding is rustc internals (`compiler/rustc_ast_lowering`):
/// `00` terminates, `01..7f` is a short literal, `80` a u16-length literal,
/// and `C0` a default placeholder. Any custom option byte rejects the whole
/// template. Sixteen pieces is plenty for the serializer shapes and caps the
/// code one site can gain.
fn decode_template(
    ctx: &Context,
    st: &State,
    images: &mut ImageCache,
    template: Value,
) -> Option<Vec<Piece>> {
    const MAX_PIECES: usize = 16;
    let (tsym, toff) = sym_off(ctx, st, template)?;
    let start = usize::try_from(toff).ok()?;
    let img = images.get(ctx, st, &tsym)?;
    let byte = |pos: usize| -> Option<u8> { img.bytes.get(pos).copied().flatten() };
    let mut pos = start;
    let mut pieces = Vec::new();
    let mut arg_index = 0usize;
    loop {
        if pieces.len() > MAX_PIECES {
            return None;
        }
        let n = byte(pos)? as usize;
        pos += 1;
        if n == 0 {
            return Some(pieces);
        }
        if n < 0x80 || n == 0x80 {
            let len = if n < 0x80 {
                n
            } else {
                let lo = byte(pos)? as usize;
                let hi = byte(pos + 1)? as usize;
                pos += 2;
                lo | (hi << 8)
            };
            let end = pos.checked_add(len)?;
            if end > img.bytes.len() {
                return None;
            }
            let off = (pos - start) as u64;
            // Keep pieces separate even when adjacent: a fallible writer
            // may observe the error check between them. Multi-piece
            // coalescing is only for writers proven infallible, and that
            // decision happens after the template is decoded.
            pieces.push(Piece::Literal {
                off,
                len: len as u64,
            });
            pos = end;
            continue;
        }
        if n != 0xC0 {
            return None;
        }
        pieces.push(Piece::Str { index: arg_index });
        arg_index += 1;
    }
}

/// The pinned core library's `fmt::Write for String` implementation is
/// `push_str; Ok(())`. This recognizable mangled shape is a fallback for the
/// return scan below when cleanup has not yet folded the return value into
/// one visible constant.
fn is_alloc_string_write_str(sym: &str) -> bool {
    sym.contains("5alloc6string")
        && sym.contains("6String")
        && sym.contains("4core3fmt5Write9write_str")
}

/// Whether every normal return of the resolved `write_str` body is the `Ok`
/// bit. `fmt::Result` is the boolean niche encoding here (`false`/`0` is
/// `Ok`); the scan is small because inlining and cleanup have already run
/// bottom-up on the callee before this pass sees its callers.
fn write_str_infallible(ctx: &Context, st: &State, method: &WriteStr) -> bool {
    if is_alloc_string_write_str(&method.sym) {
        return true;
    }
    let Some(f) = st.funcs.get(&method.sym) else {
        return false;
    };
    if !crate::has_body(ctx, f.op) {
        return false;
    }
    let mut saw = false;
    let mut scratch = Vec::new();
    for b in blocks_iter(ctx, f.op) {
        ops_into(ctx, b, &mut scratch);
        for &op in &scratch {
            if !Operation::is_op::<ReturnOp>(op, ctx) {
                continue;
            }
            saw = true;
            if op.deref(ctx).get_num_operands() != 1 {
                return false;
            }
            if const_bits_deep(ctx, st, op.deref(ctx).get_operand(ctx, 0), 0) != Some(0) {
                return false;
            }
        }
    }
    saw
}

fn write_str_infallible_cached(
    ctx: &Context,
    st: &State,
    method: &WriteStr,
    cache: &mut FxHashMap<String, bool>,
) -> bool {
    if let Some(&r) = cache.get(&method.sym) {
        return r;
    }
    let r = write_str_infallible(ctx, st, method);
    cache.insert(method.sym.clone(), r);
    r
}

fn plain_call(fn_ty: TypeHandle, exts: Exts, callee: &str) -> CallInfo {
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
        callee: Some(callee.to_string()),
        noret: false,
    }
}

/// Insert one direct `output.write_str(data, len)` call before `before`.
fn make_write_call(
    ctx: &mut Context,
    st: &mut State,
    before: Ptr<Operation>,
    method: &WriteStr,
    output: Value,
    data: Value,
    len: Value,
) -> Option<Ptr<Operation>> {
    let Ok(fty) = TypedHandle::<FuncType>::from_handle(method.ty, ctx) else {
        return None;
    };
    let nc = CallOp::new(
        ctx,
        CallOpCallable::Direct(method.ident.clone()),
        fty,
        vec![output, data, len],
    )
    .get_operation();
    let loc = before.deref(ctx).loc();
    nc.deref_mut(ctx).set_loc(loc);
    nc.insert_before(ctx, before);
    st.calls
        .insert(nc, plain_call(method.ty, method.exts.clone(), &method.sym));
    st.fmtfast_sites.insert(nc);
    Some(nc)
}

/// Replace `call` by one `output.write_str(data, len)` and move over the
/// callsite metadata whose meaning is unchanged by the callee rewrite.
fn replace_call(
    ctx: &mut Context,
    st: &mut State,
    call: Ptr<Operation>,
    method: &WriteStr,
    output: Value,
    data: Value,
    len: Value,
) -> bool {
    let Some(nc) = make_write_call(ctx, st, call, method, output, data, len) else {
        return false;
    };
    if call.deref(ctx).get_num_results() > 0 {
        let old = call.deref(ctx).get_result(ctx, 0);
        let new = nc.deref(ctx).get_result(ctx, 0);
        old.replace_all_uses_with(ctx, &new);
    }
    if let Some(u) = st.invokes.remove(call) {
        st.invokes.insert(ctx, nc, u);
    }
    if let Some(e) = st.expect.remove(call) {
        st.expect.insert(nc, e);
    }
    if let Some(h) = st.inline_hist.remove(call) {
        st.inline_hist.insert(nc, h);
    }
    if st.last_call == Some(call) {
        st.last_call = Some(nc);
    }
    st.calls.remove(call);
    Operation::erase(call, ctx);
    true
}

/// The proven form of a template piece. For a string placeholder only the
/// address of the captured `&str` (or `&&str`) object is needed; its two
/// fields are read at the point where core's formatter would have read them.
#[derive(Clone, Copy)]
enum ProvenPiece {
    Literal { off: u64, len: u64 },
    Str { value: Value, kind: StrFmt },
}

/// Prove every dynamic piece before inserting anything, so a late refusal
/// leaves the original call completely untouched.
fn prove_pieces(
    ctx: &Context,
    st: &State,
    dom_slot: &mut Option<crate::domcheck::Dom>,
    dead_slot: &mut Option<FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>>>,
    fop: Ptr<Operation>,
    call: Ptr<Operation>,
    fmtargs: Value,
    pieces: &[Piece],
    ext: bool,
) -> Option<Vec<ProvenPiece>> {
    let needs_args = pieces.iter().any(|p| matches!(p, Piece::Str { .. }));
    let mem = if needs_args {
        if dom_slot.is_none() {
            *dom_slot = crate::domcheck::Dom::new(ctx, st, fop);
        }
        if dead_slot.is_none() {
            *dead_slot = Some(fmt_dead_arms(ctx, st, fop));
        }
        let (Some(dom), Some(dead)) = (dom_slot.as_ref(), dead_slot.as_ref()) else {
            return None;
        };
        Some(argument_memory(ctx, st, dom, dead, call, fmtargs)?)
    } else {
        None
    };
    let mut out = Vec::with_capacity(pieces.len());
    for &piece in pieces {
        match piece {
            Piece::Literal { off, len } => out.push(ProvenPiece::Literal { off, len }),
            Piece::Str { index } => {
                let (value, formatter) =
                    argument_at(ctx, st, dom_slot, fop, call, mem.as_ref()?, index)?;
                let Some(ConstVal::Sym { sym, off: 0 }) = st.consts.get(formatter) else {
                    return None;
                };
                let Some(kind) = classify_display_str(sym, ext) else {
                    return None;
                };
                out.push(ProvenPiece::Str { value, kind });
            }
        }
    }
    Some(out)
}

/// Materialize the data/len pair of one proven piece immediately before
/// `before`. Dynamic pairs are loaded at this position rather than hoisted:
/// if the output object aliases the format temporaries, this keeps the same
/// write/read interleaving as core's formatter loop.
fn emit_piece(
    ctx: &mut Context,
    st: &mut State,
    before: Ptr<Operation>,
    template: Value,
    len_ty: TypeHandle,
    piece: ProvenPiece,
) -> (Value, Value) {
    match piece {
        ProvenPiece::Literal { off, len } => {
            let data = crate::sroa::ptr_plus(ctx, st, template, off, before);
            let len = crate::sroa::mk_const(ctx, st, len_ty, ConstVal::Bits(len as u128));
            (data, len)
        }
        ProvenPiece::Str { value, kind } => {
            // `<&str as Display>::fmt` receives a pointer to the captured
            // `&str` object (`&&str` adds one thin-pointer indirection).
            // With default options it is exactly a `write_str` of that
            // object's data pointer and length.
            let ptr_ty: TypeHandle = PointerType::get(ctx, 0).into();
            let str_ptr = match kind {
                StrFmt::RefStr => value,
                StrFmt::RefRefStr => {
                    let il = LoadOp::new(ctx, value, ptr_ty);
                    il.set_alignment(ctx, st.target.ptr_bytes() as u32);
                    let io = il.get_operation();
                    io.insert_before(ctx, before);
                    io.deref(ctx).get_result(ctx, 0)
                }
            };
            let dpl = LoadOp::new(ctx, str_ptr, ptr_ty);
            dpl.set_alignment(ctx, st.target.ptr_bytes() as u32);
            let dp = dpl.get_operation();
            dp.insert_before(ctx, before);
            let data = dp.deref(ctx).get_result(ctx, 0);
            let lp = crate::sroa::ptr_plus(ctx, st, str_ptr, st.target.ptr_bytes(), before);
            let llo = LoadOp::new(ctx, lp, len_ty);
            llo.set_alignment(ctx, st.target.ptr_bytes() as u32);
            let ll = llo.get_operation();
            ll.insert_before(ctx, before);
            let len = ll.deref(ctx).get_result(ctx, 0);
            (data, len)
        }
    }
}

/// The `Ok` bit of the `fmt::Result` return, as a side-table constant of the
/// original call's result type.
fn ok_const(ctx: &mut Context, st: &mut State, call: Ptr<Operation>) -> Option<Value> {
    if call.deref(ctx).get_num_results() == 0 {
        return None;
    }
    let r = call.deref(ctx).get_result(ctx, 0);
    Some(crate::sroa::mk_const(
        ctx,
        st,
        r.get_type(ctx),
        ConstVal::Bits(0),
    ))
}

/// Erase a call proven to do nothing and return `Ok` (the empty template).
/// Even an invoke edge is exact to drop: there is no write and no unwind.
fn replace_no_writes(ctx: &mut Context, st: &mut State, call: Ptr<Operation>) -> bool {
    if let Some(ok) = ok_const(ctx, st, call) {
        call.deref(ctx)
            .get_result(ctx, 0)
            .replace_all_uses_with(ctx, &ok);
    }
    st.invokes.remove(call);
    st.expect.remove(call);
    st.inline_hist.remove(call);
    if st.last_call == Some(call) {
        st.last_call = None;
    }
    st.calls.remove(call);
    Operation::erase(call, ctx);
    true
}

/// Replace a single-write `core::fmt::write(output, vtable, ...)` whose
/// `vtable` is a runtime SSA pointer (`&mut Formatter` / `&mut dyn Write`) by
/// loading `write_str` from slot 3 of `vtable` and calling it indirectly.
fn replace_indirect_call(
    ctx: &mut Context,
    st: &mut State,
    call: Ptr<Operation>,
    vtable: Value,
    output: Value,
    data: Value,
    len: Value,
    len_ty: TypeHandle,
) -> bool {
    let Some(orig_info) = st.calls.get(call) else {
        return false;
    };
    let ret_ext = orig_info.exts.ret;
    let orig_cc = orig_info.cc;
    let res_ty = call.deref(ctx).get_result(ctx, 0).get_type(ctx);
    let ptr_ty: TypeHandle = PointerType::get(ctx, 0).into();
    let fty = FuncType::get(ctx, res_ty, vec![ptr_ty, ptr_ty, len_ty], false);
    let fn_ty: TypeHandle = fty.into();

    let fn_slot = crate::sroa::ptr_plus(ctx, st, vtable, 3 * st.target.ptr_bytes(), call);
    let fl = LoadOp::new(ctx, fn_slot, ptr_ty);
    fl.set_alignment(ctx, st.target.ptr_bytes() as u32);
    let flop = fl.get_operation();
    let loc = call.deref(ctx).loc();
    flop.deref_mut(ctx).set_loc(loc.clone());
    flop.insert_before(ctx, call);
    let fn_ptr = flop.deref(ctx).get_result(ctx, 0);

    let nc = CallOp::new(
        ctx,
        CallOpCallable::Indirect(fn_ptr),
        fty,
        vec![output, data, len],
    )
    .get_operation();
    nc.deref_mut(ctx).set_loc(loc);
    nc.insert_before(ctx, call);

    let exts = Exts {
        params: vec![crate::state::ArgExt::None; 3],
        ret: ret_ext,
        sret_size: 0,
    };
    let mut ci = plain_call(fn_ty, exts, "");
    ci.callee = None;
    ci.cc = orig_cc;
    st.calls.insert(nc, ci);

    let old = call.deref(ctx).get_result(ctx, 0);
    let new = nc.deref(ctx).get_result(ctx, 0);
    old.replace_all_uses_with(ctx, &new);
    if let Some(u) = st.invokes.remove(call) {
        st.invokes.insert(ctx, nc, u);
    }
    if let Some(e) = st.expect.remove(call) {
        st.expect.insert(nc, e);
    }
    if let Some(h) = st.inline_hist.remove(call) {
        st.inline_hist.insert(nc, h);
    }
    if st.last_call == Some(call) {
        st.last_call = Some(nc);
    }
    st.calls.remove(call);
    Operation::erase(call, ctx);
    true
}

/// Replace a multi-piece call by all of its writes in order. This is exact
/// only when every write returns `Ok`: core's loop stops at the first error,
/// while this straight-line sequence cannot model that control dependence
/// without splitting the block. Under `PLIRON_FMTFAST_EXT=1`, invoke sites
/// with a 0-argument landing pad are also rewritten by attaching the same
/// unwind pad to each piece and splitting the block after each invoke.
#[allow(clippy::too_many_arguments)]
fn replace_sequence(
    ctx: &mut Context,
    st: &mut State,
    dom_slot: &mut Option<crate::domcheck::Dom>,
    dead_slot: &mut Option<FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>>>,
    call: Ptr<Operation>,
    method: &WriteStr,
    output: Value,
    template: Value,
    len_ty: TypeHandle,
    pieces: &[ProvenPiece],
    infallible: &mut FxHashMap<String, bool>,
    ext: bool,
) -> bool {
    if !write_str_infallible_cached(ctx, st, method, infallible) {
        return false;
    }
    let unwind = st.invokes.get(call).copied();
    if let Some((pad, _)) = unwind
        && (!ext || pad.deref(ctx).get_num_arguments() != 0)
    {
        return false;
    }
    if TypedHandle::<FuncType>::from_handle(method.ty, ctx).is_err() {
        return false;
    }
    let mut created = Vec::with_capacity(pieces.len());
    for &piece in pieces {
        let (data, len) = emit_piece(ctx, st, call, template, len_ty, piece);
        let Some(nc) = make_write_call(ctx, st, call, method, output, data, len) else {
            return false;
        };
        if let Some(u) = unwind {
            st.invokes.insert(ctx, nc, u);
        }
        created.push(nc);
    }
    if let Some(ok) = ok_const(ctx, st, call) {
        call.deref(ctx)
            .get_result(ctx, 0)
            .replace_all_uses_with(ctx, &ok);
    }
    st.invokes.remove(call);
    st.expect.remove(call);
    st.inline_hist.remove(call);
    if st.last_call == Some(call) {
        st.last_call = created.last().copied();
    }
    st.calls.remove(call);
    Operation::erase(call, ctx);
    if unwind.is_some() {
        let mut split_any = false;
        for nc in created {
            if crate::inline::end_block_at_invoke(ctx, st, nc).is_some() {
                split_any = true;
            }
        }
        if split_any {
            *dom_slot = None;
            *dead_slot = None;
        }
    }
    true
}

/// Rewrite the constant-template single-write shapes, and the multi-piece
/// literal/`&str` language for a provably infallible writer.
fn rewrite_site(
    ctx: &mut Context,
    st: &mut State,
    images: &mut ImageCache,
    dom_slot: &mut Option<crate::domcheck::Dom>,
    dead_slot: &mut Option<FxHashMap<Value, FxHashSet<Ptr<pliron::basic_block::BasicBlock>>>>,
    fop: Ptr<Operation>,
    call: Ptr<Operation>,
    infallible: &mut FxHashMap<String, bool>,
) -> bool {
    let ext = fmtfast_ext();
    let c = Operation::get_op::<CallOp>(call, ctx).unwrap();
    let args = c.args(ctx);
    let [output, vtable, template, fmtargs] = args.as_slice() else {
        return false;
    };
    if call.deref(ctx).get_num_results() != 1
        || !matches!(
            classify(ctx, call.deref(ctx).get_result(ctx, 0).get_type(ctx)),
            TyK::Int(1)
        )
        || !args
            .iter()
            .all(|&a| matches!(classify(ctx, a.get_type(ctx)), TyK::Ptr))
    {
        return false;
    }
    let (output, vtable, template, fmtargs) = (*output, *vtable, *template, *fmtargs);
    let Some(method) = write_str_method(ctx, st, images, vtable) else {
        // Dynamic SSA `vtable` (`&mut Formatter` / `&mut dyn fmt::Write`):
        // single-piece templates still reduce to one `vtable.write_str` call.
        // Reject known global symbols (`sym_off` is `Some`), which failed
        // `write_str_method` because the global is mutable or malformed.
        if !ext || sym_off(ctx, st, vtable).is_some() {
            return false;
        }
        let len_ty: TypeHandle = pliron::builtin::types::IntegerType::get(
            ctx,
            st.target.ptr_bits,
            pliron::builtin::types::Signedness::Signless,
        )
        .into();
        if let Some(bits) = const_bits_deep(ctx, st, fmtargs, 0)
            && bits & 1 == 1
        {
            let len = crate::sroa::mk_const(ctx, st, len_ty, ConstVal::Bits(bits >> 1));
            return replace_indirect_call(ctx, st, call, vtable, output, template, len, len_ty);
        }
        let Some(pieces) = decode_template(ctx, st, images, template) else {
            return false;
        };
        if pieces.is_empty() {
            return replace_no_writes(ctx, st, call);
        }
        if pieces.len() != 1 {
            return false;
        }
        let Some(proven) = prove_pieces(
            ctx, st, dom_slot, dead_slot, fop, call, fmtargs, &pieces, ext,
        ) else {
            return false;
        };
        let (data, len) = emit_piece(ctx, st, call, template, len_ty, proven[0]);
        return replace_indirect_call(ctx, st, call, vtable, output, data, len, len_ty);
    };
    let TyK::Func(_, wargs, false) = classify(ctx, method.ty) else {
        return false;
    };
    let len_ty = wargs[2];

    // `Arguments::from_str`: `args` is the integer `len << 1 | 1` transmuted
    // to the notional argument pointer. `core::fmt::write` immediately turns
    // this into exactly one `write_str(template, len)` call.
    if let Some(bits) = const_bits_deep(ctx, st, fmtargs, 0)
        && bits & 1 == 1
    {
        let len = crate::sroa::mk_const(ctx, st, len_ty, ConstVal::Bits(bits >> 1));
        return replace_call(ctx, st, call, &method, output, template, len);
    }

    let Some(pieces) = decode_template(ctx, st, images, template) else {
        return false;
    };
    if pieces.is_empty() {
        return replace_no_writes(ctx, st, call);
    }
    let Some(proven) = prove_pieces(
        ctx, st, dom_slot, dead_slot, fop, call, fmtargs, &pieces, ext,
    ) else {
        return false;
    };
    if proven.len() == 1 {
        let (data, len) = emit_piece(ctx, st, call, template, len_ty, proven[0]);
        return replace_call(ctx, st, call, &method, output, data, len);
    }
    replace_sequence(
        ctx, st, dom_slot, dead_slot, call, &method, output, template, len_ty, &proven,
        infallible, ext,
    )
}

/// Scan the CGU for rewriteable `core::fmt::write` calls. Linear in the IR
/// size; the memory-cone proof runs only for direct calls to the fmt symbol.
pub fn run(ctx: &mut Context, st: &mut State, images: &mut ImageCache) -> usize {
    struct Site {
        fop: Ptr<Operation>,
        op: Ptr<Operation>,
    }
    let mut by_fn: FxHashMap<String, Vec<Site>> = FxHashMap::default();
    let mut scratch = Vec::new();
    for (name, f) in st.funcs.iter() {
        if !crate::opt_body(ctx, st, f.op) {
            continue;
        }
        for b in blocks_iter(ctx, f.op) {
            ops_into(ctx, b, &mut scratch);
            for &op in &scratch {
                if Operation::get_op::<CallOp>(op, ctx).is_some()
                    && direct_callee(ctx, st, op).is_some_and(|s| is_fmt_write(s))
                {
                    by_fn
                        .entry(name.clone())
                        .or_default()
                        .push(Site { fop: f.op, op });
                }
            }
        }
    }
    let mut n = 0;
    let mut infallible = FxHashMap::default();
    for (name, sites) in by_fn {
        let mut dom = None;
        let mut dead = None;
        for site in sites {
            if rewrite_site(
                ctx,
                st,
                images,
                &mut dom,
                &mut dead,
                site.fop,
                site.op,
                &mut infallible,
            ) {
                n += 1;
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::fmtfast", tracing::Level::DEBUG)
                {
                    tracing::debug!(target: "pliron::fmtfast", "fmtfast {name}: rewrote a core::fmt::write call");
                }
            }
        }
    }
    if n > 0
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats", "fmtfast {}: {n} fmt writes", st.cgu);
    }
    n
}
