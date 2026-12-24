//! Loads from immutable globals with a known initializer become constants
//! (LLVM folds these in instcombine). Cranelift can't: it has no view of
//! global initializers. codegen_ssa puts every non-scalar constant (e.g. a
//! `None::<char>`) in a private global and loads from it.

use cranelift_module::Linkage;
use pliron::{
    builtin::{
        attributes::StringAttr,
        types::{IntegerType, Signedness},
    },
    context::{Context, Ptr},
    linked_list::ContainsLinkedList,
    op::Op,
    operation::Operation,
    r#type::{TypeHandle, Typed},
    value::Value,
};
use pliron_llvm::{
    op_interfaces::AlignableOpInterface,
    ops::{CallIntrinsicOp, GetElementPtrOp, LoadOp, StoreOp},
    types::{FuncType, VoidType},
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::opt_body;
use crate::sroa::{gep_offset, mk_const};
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify, size_align, struct_offsets};

/// Byte image of a constant: known bytes, plus pointer relocations by offset.
#[derive(Default)]
pub(crate) struct Image {
    pub(crate) bytes: Vec<Option<u8>>,
    pub(crate) relocs: FxHashMap<usize, (String, i64)>,
}

pub(crate) fn image(ctx: &Context, st: &State, v: Value, out: &mut Image) -> Option<()> {
    let ty = v.get_type(ctx);
    let (size, _) = size_align(ctx, ty);
    let start = out.bytes.len();
    match st.consts.get(v)? {
        ConstVal::Bits(b) if size <= 16 => out
            .bytes
            .extend(b.to_le_bytes()[..size as usize].iter().map(|&x| Some(x))),
        ConstVal::Zero => out.bytes.extend((0..size).map(|_| Some(0))),
        ConstVal::Bytes(bs) if bs.len() as u64 == size => {
            out.bytes.extend(bs.iter().map(|&x| Some(x)))
        }
        // Pointer-sized reloc (a fn/struct address): on wasm32 pointers
        // are 4 bytes, so this must not assume 8.
        ConstVal::Sym { sym, off } if size == st.target.ptr_bytes() => {
            out.relocs.insert(start, (sym.clone(), *off));
            out.bytes.extend(vec![None; size as usize]);
        }
        ConstVal::Agg(es) => {
            let offs = match classify(ctx, ty) {
                TyK::Struct(fs, packed) => struct_offsets(ctx, &fs, packed).0,
                TyK::Array(e, _) | TyK::Vector(e, _) => {
                    let s = size_align(ctx, e).0;
                    (0..es.len() as u64).map(|i| i * s).collect()
                }
                _ => return None,
            };
            for (&e, &o) in es.iter().zip(&offs) {
                // Padding is undefined: leave it unknown.
                out.bytes.resize(start + o as usize, None);
                image(ctx, st, e, out)?;
            }
        }
        _ => return None,
    }
    if out.bytes.len() > start + size as usize {
        return None;
    }
    out.bytes.resize(start + size as usize, None);
    Some(())
}

/// The global symbol and byte offset `p` points at, if constant.
pub(crate) fn sym_off(ctx: &Context, st: &State, p: Value) -> Option<(String, i64)> {
    if let Some(ConstVal::Sym { sym, off }) = st.consts.get(p) {
        return Some((sym.clone(), *off));
    }
    let op = p.defining_op()?;
    Operation::get_op::<GetElementPtrOp>(op, ctx)?;
    let o = gep_offset(ctx, st, op)?;
    let (s, base) = sym_off(ctx, st, op.deref(ctx).get_operand(ctx, 0))?;
    Some((s, base + o))
}

/// If `p` is derived from a global symbol strictly via `inbounds` GEPs
/// (allowing dynamic indices), return that global symbol name. Every byte
/// accessed by a non-volatile load through `p` must lie inside `sym`'s
/// allocation, so if `sym` is immutable and filled with one repeated byte
/// `b0`, an `i8` load from `p` is guaranteed to return `b0`.
fn inbounds_sym_root(ctx: &Context, st: &State, mut p: Value) -> Option<String> {
    let mut saw_gep = false;
    for _ in 0..8 {
        if let Some(ConstVal::Sym { sym, .. }) = st.consts.get(p) {
            return saw_gep.then(|| sym.clone());
        }
        let op = p.defining_op()?;
        let gep = Operation::get_op::<GetElementPtrOp>(op, ctx)?;
        let is_inbounds = st.inbounds.contains(op)
            || gep
                .no_wrap_flags(ctx)
                .contains(pliron_llvm::attributes::GepNoWrapFlags::INBOUNDS);
        if !is_inbounds {
            return None;
        }
        saw_gep = true;
        p = op.deref(ctx).get_operand(ctx, 0);
    }
    None
}

/// If `img` has at least one byte, no relocations, and every byte is known and
/// equal to the same byte `b0`, return `Some(b0)`.
fn uniform_byte(img: &Image) -> Option<u8> {
    let first = (*img.bytes.first()?)?;
    if !img.relocs.is_empty() {
        return None;
    }
    img.bytes.iter().all(|&b| b == Some(first)).then_some(first)
}

/// Constant loaded by `ty`-typed `load` of `img` at `off`.
fn fold(ctx: &Context, img: &Image, off: i64, ty: TypeHandle) -> Option<ConstVal> {
    let (n, _) = size_align(ctx, ty);
    let off = usize::try_from(off).ok()?;
    let bytes = img.bytes.get(off..off + n as usize)?;
    let known = || -> Option<u128> {
        let mut b = [0u8; 16];
        for (i, x) in bytes.iter().enumerate() {
            b[i] = (*x)?;
        }
        Some(u128::from_le_bytes(b))
    };
    match classify(ctx, ty) {
        TyK::Ptr => {
            if let Some((sym, o)) = img.relocs.get(&off) {
                return Some(ConstVal::Sym {
                    sym: sym.clone(),
                    off: *o,
                });
            }
            (known()? == 0).then_some(ConstVal::Zero)
        }
        TyK::Int(w) if w <= 128 && w % 8 == 0 => Some(ConstVal::Bits(known()?)),
        TyK::F32 | TyK::F64 => Some(ConstVal::Bits(known()?)),
        _ => None,
    }
}

/// A foldable global's initializer size, if `sym` is one: immutable, not
/// thread-local, defined here, with a known initializer.
fn const_global_size(ctx: &Context, st: &State, sym: &str) -> Option<u64> {
    let g = st.globals.get(sym)?;
    if g.mutable || g.tls || matches!(g.linkage, Linkage::Import | Linkage::Preemptible) {
        return None;
    }
    Some(size_align(ctx, g.init?.get_type(ctx)).0)
}

/// The uses of alloca `a` if it is only written by one whole-object
/// `llvm.memcpy` from constant memory and otherwise only read: returns the
/// copy and the lifetime markers (to erase) and the source address.
fn const_copy(ctx: &Context, st: &State, a: Value) -> Option<(Ptr<Operation>, Vec<Ptr<Operation>>, (String, i64))> {
    let size = st.allocas.get(a)?.0;
    let mut init = None;
    let mut markers = Vec::new();
    // (pointer, is the alloca itself)
    let mut work = vec![(a, true)];
    while let Some((p, root)) = work.pop() {
        for u in p.uses_iter(ctx) {
            let o = u.user_op();
            let i = u.find_index(ctx);
            if Operation::is_op::<LoadOp>(o, ctx) {
                if st.volatile.contains(o) {
                    return None;
                }
            } else if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                if i != 0 {
                    return None;
                }
                work.push((o.deref(ctx).get_result(ctx, 0), false));
            } else {
                match st.intrinsics.get(o).map(|s| s.as_str()) {
                    Some("llvm.lifetime.start" | "llvm.lifetime.end") if root => markers.push(o),
                    // Read as a copy source.
                    Some("llvm.memcpy" | "llvm.memmove") if i == 1 && !st.volatile.contains(o) => {}
                    // The one write: the whole object, from constant memory.
                    Some("llvm.memcpy") if i == 0 && root && init.is_none() && !st.volatile.contains(o) => {
                        let src = o.deref(ctx).get_operand(ctx, 1);
                        let n = crate::sroa::const_int(ctx, st, o.deref(ctx).get_operand(ctx, 2))?;
                        let (sym, off) = sym_off(ctx, st, src)?;
                        let gsize = const_global_size(ctx, st, &sym)?;
                        if n != size as i128 || off < 0 || off as u64 + size > gsize {
                            return None;
                        }
                        init = Some((o, (sym, off)));
                    }
                    _ => return None,
                }
            }
        }
    }
    let (m, src) = init?;
    Some((m, markers, src))
}

/// LLVM's `isOnlyCopiedFromConstantMemory`: an alloca whose only write is
/// a whole-object `memcpy` from an immutable global is the global. Reads
/// before the copy were undefined, so reading the global there is a
/// refinement. Uses become the global's address, so `run` can fold the
/// loads; rustc materializes `const` arrays this way (blake3's
/// `MSG_SCHEDULE[round]`: an 896-byte table copied to the stack, then a
/// row of it copied again, and every message index loaded back and bounds
/// checked). Iterates: replacing one copy's alloca makes copies out of it
/// copies from the global. `PLIRON_CONSTCOPY=0` disables.
// r[impl iropt.constload.copy]
pub fn forward_copies(ctx: &mut Context, st: &mut State) {
    let fns: Vec<_> = st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| opt_body(ctx, st, f))
        .collect();
    let mut n = 0;
    for f in fns {
        loop {
            let mut changed = false;
            for al in crate::sroa::allocas(ctx, f) {
                let a = al.deref(ctx).get_result(ctx, 0);
                let Some((m, markers, (sym, off))) = const_copy(ctx, st, a) else {
                    continue;
                };
                if !crate::bisect_in("constcopy", "") {
                    continue;
                }
                for o in std::iter::once(m).chain(markers) {
                    st.intrinsics.remove(o);
                    Operation::erase(o, ctx);
                }
                let g = mk_const(ctx, st, a.get_type(ctx), ConstVal::Sym { sym, off });
                a.replace_all_uses_with(ctx, &g);
                st.allocas.remove(a);
                st.promoted.remove(a);
                Operation::erase(al, ctx);
                n += 1;
                changed = true;
            }
            if !changed {
                break;
            }
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats", "constcopy {}: {n} allocas", st.cgu)
    }
}

// r[impl iropt.constload]
/// Const-global byte images, built on first use and shared across the
/// functions a caller folds (`run`, the inliner's callee simplification).
#[derive(Default)]
pub struct ImageCache(pub(crate) FxHashMap<String, Option<Image>>);

impl ImageCache {
    /// Immutable-global byte image used by the constant-memory folds.
    pub(crate) fn get(&mut self, ctx: &Context, st: &State, sym: &str) -> Option<&Image> {
        self.0
            .entry(sym.to_string())
            .or_insert_with(|| {
                let g = st.globals.get(sym)?;
                if g.mutable || g.tls || matches!(g.linkage, Linkage::Import | Linkage::Preemptible) {
                    return None;
                }
                let mut img = Image::default();
                image(ctx, st, g.init?, &mut img)?;
                Some(img)
            })
            .as_ref()
    }
}

/// Fold a `ty`-typed load from immutable global `sym` at byte offset `off`.
pub(crate) fn fold_at(
    ctx: &Context,
    st: &State,
    images: &mut ImageCache,
    sym: &str,
    off: i64,
    ty: TypeHandle,
) -> Option<ConstVal> {
    let img = images.get(ctx, st, sym)?;
    fold(ctx, img, off, ty)
}

/// Whether any global could fold at all.
pub fn any_foldable(st: &State) -> bool {
    st.globals.values().any(|g| {
        !g.mutable
            && !g.tls
            && !matches!(g.linkage, Linkage::Import | Linkage::Preemptible)
            && g.init.is_some()
    })
}

/// Fold `f`'s loads from immutable globals; returns how many folded.
pub fn run_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>, images: &mut ImageCache) -> usize {
    let mut n = 0;
    let ops: Vec<Ptr<Operation>> = f
        .deref(ctx)
        .get_region(ctx, 0)
        .deref(ctx)
        .iter(ctx)
        .flat_map(|b| b.deref(ctx).collect_vec(ctx))
        .collect();
    for op in ops {
        if st.volatile.contains(op) {
            continue;
        }
        // Fold `llvm.memcpy(dst, @const_global + off, n)` when the source
        // bytes are all known and reloc-free: 1/2/4/8-byte copies become
        // constant stores (align 1), larger uniform copies (e.g. zero-init
        // `[CONST; N]` arrays like `tiny-skia`'s `TRANSPARENT`) become
        // `llvm.memset` so SROA/loadfwd/SLP see the constants instead of
        // repeated GOT loads.
        if st.intrinsics.get(op).map(|s| s.as_str()) == Some("llvm.memcpy") {
            let (dst, src, len_v) = {
                let o = op.deref(ctx);
                (o.get_operand(ctx, 0), o.get_operand(ctx, 1), o.get_operand(ctx, 2))
            };
            let Some(len) = crate::sroa::const_int(ctx, st, len_v)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0)
            else {
                continue;
            };
            let Some((sym, off)) = sym_off(ctx, st, src) else {
                continue;
            };
            let Some(off_u) = usize::try_from(off).ok() else {
                continue;
            };
            let Some(img) = images.get(ctx, st, &sym) else { continue };
            let Some(bytes) = img.bytes.get(off_u..off_u.saturating_add(len)) else {
                continue;
            };
            if img.relocs.keys().any(|&k| k >= off_u && k < off_u + len) {
                continue;
            }
            if bytes.iter().any(|b| b.is_none()) {
                continue;
            }
            if matches!(len, 1 | 2 | 4 | 8) {
                if !crate::bisect_in("constload", "") {
                    continue;
                }
                let mut buf = [0u8; 16];
                for (i, b) in bytes.iter().enumerate() {
                    buf[i] = b.unwrap();
                }
                let bits = u128::from_le_bytes(buf);
                let ity: TypeHandle =
                    IntegerType::get(ctx, (len * 8) as u32, Signedness::Signless).into();
                let k = mk_const(ctx, st, ity, ConstVal::Bits(bits));
                let st_op = StoreOp::new(ctx, k, dst);
                st_op.set_alignment(ctx, 1);
                st_op.get_operation().insert_before(ctx, op);
                st.intrinsics.remove(op);
                Operation::erase(op, ctx);
                n += 1;
                continue;
            }
            let first = bytes[0].unwrap();
            if bytes.iter().all(|&b| b == Some(first)) {
                if !crate::bisect_in("constload", "") {
                    continue;
                }
                let i8_ty: TypeHandle = IntegerType::get(ctx, 8, Signedness::Signless).into();
                let val = mk_const(ctx, st, i8_ty, ConstVal::Bits(first as u128));
                let void_ty: TypeHandle = VoidType::get(ctx).into();
                let fty = FuncType::get(
                    ctx,
                    void_ty,
                    vec![dst.get_type(ctx), i8_ty, len_v.get_type(ctx)],
                    false,
                );
                let ms = CallIntrinsicOp::new(
                    ctx,
                    StringAttr::new("llvm.memset".to_string()),
                    fty,
                    vec![dst, val, len_v],
                )
                .get_operation();
                ms.insert_before(ctx, op);
                st.intrinsics.insert(ms, "llvm.memset".to_string());
                st.intrinsics.remove(op);
                Operation::erase(op, ctx);
                n += 1;
                continue;
            }
            continue;
        }
        if !Operation::is_op::<LoadOp>(op, ctx) {
            continue;
        }
        let Some((sym, off)) = sym_off(ctx, st, op.deref(ctx).get_operand(ctx, 0)) else {
            // `PLIRON_CONSTLOAD_UNIFORM=1` (opt-in): fold a non-volatile `i8`
            // load from an `inbounds` (possibly dynamic) GEP into an immutable
            // global whose bytes are all identical (e.g. `core::fmt`'s 64-byte
            // `ZEROES` string). Turns `ZEROES.is_char_boundary(n)` constant
            // true and lets the linker strip `slice_error_fail_rt` and friends.
            static UNIFORM: pliron_cfg::EnvMemo<bool> =
                pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_CONSTLOAD_UNIFORM", "1"));
            if *UNIFORM
                && !st.volatile.contains(op)
            {
                let (r, ptr, rty) = {
                    let o = op.deref(ctx);
                    let r = o.get_result(ctx, 0);
                    (r, o.get_operand(ctx, 0), r.get_type(ctx))
                };
                if matches!(classify(ctx, rty), TyK::Int(8))
                    && let Some(sym) = inbounds_sym_root(ctx, st, ptr)
                    && let Some(b0) = images.get(ctx, st, &sym).and_then(uniform_byte)
                    && crate::bisect_in("constload", "")
                {
                    let k = mk_const(ctx, st, rty, ConstVal::Bits(b0 as u128));
                    r.replace_all_uses_with(ctx, &k);
                    Operation::erase(op, ctx);
                    n += 1;
                    continue;
                }
            }
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::constload", tracing::Level::TRACE) {
                // what the address chain roots at, when a gep chain ends at a constant
                let mut p = op.deref(ctx).get_operand(ctx, 0);
                let mut why = String::new();
                for _ in 0..4 {
                    if let Some(c) = st.consts.get(p) {
                        why = format!("root const {c:?}");
                        break;
                    }
                    let Some(d) = p.defining_op() else { why = "block arg".into(); break };
                    if !Operation::is_op::<GetElementPtrOp>(d, ctx) { why = format!("op {}", Operation::get_opid(d, ctx)); break; }
                    if gep_offset(ctx, st, d).is_none() { why = "variable gep".into(); break; }
                    p = d.deref(ctx).get_operand(ctx, 0);
                }
                if why.starts_with("root const") || why == "variable gep" {
                    tracing::trace!(target: "pliron::constload", "constload unresolved: {why}");
                }
            }
            continue;
        };
        let r = op.deref(ctx).get_result(ctx, 0);
        let rty = r.get_type(ctx);
        let cv = images.get(ctx, st, &sym).and_then(|img| fold(ctx, img, off, rty));
        let Some(cv) = cv else {
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::constload", tracing::Level::DEBUG) {
                let why = match st.globals.get(&sym) {
                    None => "no global".to_string(),
                    Some(g) => format!(
                        "mutable {} tls {} linkage {:?} init {} image {}",
                        g.mutable, g.tls, g.linkage, g.init.is_some(), images.0.get(&sym).is_some_and(|i| i.is_some())
                    ),
                };
                let fname = f.deref(ctx).attr_find_key_str(ctx, "sym_name").map(|v| format!("{v:?}")).unwrap_or_default();
                tracing::debug!(target: "pliron::constload", "constload miss: {sym}+{off} in {fname}: {why}");
            }
            continue;
        };
        if !crate::bisect_in("constload", "") {
            continue;
        }
        let k = mk_const(ctx, st, r.get_type(ctx), cv);
        r.replace_all_uses_with(ctx, &k);
        Operation::erase(op, ctx);
        n += 1;
    }
    n
}

pub fn run(ctx: &mut Context, st: &mut State) {
    run_impl(ctx, st, None);
}

/// `constload::run` restricted to a name set — the devirt window's
/// `constload2` cleanup uses it so only bodies the round touched are
/// re-scanned.
pub fn run_in(ctx: &mut Context, st: &mut State, fns: &FxHashSet<String>) {
    run_impl(ctx, st, Some(fns));
}

fn run_impl(ctx: &mut Context, st: &mut State, filt: Option<&FxHashSet<String>>) {
    // Nothing folds unless some global is a foldable const image.
    if !any_foldable(st) {
        return;
    }
    let mut images = ImageCache::default();
    let fns: Vec<_> = st
        .funcs
        .iter()
        .filter(|(n, f)| filt.is_none_or(|s| s.contains(n.as_str())) && opt_body(ctx, st, f.op))
        .map(|(_, f)| f.op)
        .collect();
    let mut n = 0;
    for f in fns {
        n += run_fn(ctx, st, f, &mut images);
    }
    // The main post-SROA constload is also where format templates, vtables
    // and the scalarized rt::Argument stores are all visible together. The
    // devirt round immediately after this can still inline the direct
    // write_str calls the rewrite creates. Kept out of constload2: the first
    // run is the canonical shape and a second whole-CGU scan would only cost
    // compile time.
    if filt.is_none() && crate::env_is("PLIRON_FMTFAST", "1") {
        crate::fmtfast::run(ctx, st, &mut images);
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "constload {}: {n} loads folded", st.cgu)
        };
    }
}
