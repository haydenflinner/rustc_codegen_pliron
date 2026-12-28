//! pliron LLVM dialect -> Cranelift IR -> object file.
//!
//! Aggregates are kept as SSA "leaf lists" (one Cranelift value per scalar
//! leaf), so extract/insertvalue are free and loads/stores are per-leaf.

use std::sync::Arc;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::{Ieee32, Ieee64};
use cranelift_codegen::ir::{
    self, AbiParam, ArgumentPurpose, Block, FuncRef, GlobalValue, InstBuilder, MemFlagsData,
    Signature, StackSlotData, StackSlotKind, TrapCode, Type as ClType, types as clt,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig, TargetIsa};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::{BranchOpInterface, CallOpCallable, CallOpInterface};
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, op_cast};
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::{FCmpPredicateAttr, GepNoWrapFlags, ICmpPredicateAttr};
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::{SmallVec, smallvec};

use crate::context::{ArgExt, ConstVal, Exts, State, mask};
use crate::types::{
    TyK, align_to, classify, leaf_range, leaves, size_align, struct_offsets, va_indirect,
};
use crate::{address_taken, has_body};

type Vals = SmallVec<[ir::Value; 2]>;

/// True when `root` (a local over-aligned `AllocaOp` result) never escapes
/// through anything that could observe or require `>16`-byte alignment:
/// every transitive use through `GetElementPtrOp` / pointer `BitcastOp` /
/// `AddrSpaceCastOp` is the address operand of a non-volatile `LoadOp` or
/// `StoreOp`.
fn alloca_safe_align16(ctx: &Context, st: &State, root: Value) -> bool {
    let mut work = vec![root];
    let mut seen = FxHashSet::default();
    seen.insert(root);
    let mut steps = 0usize;
    while let Some(v) = work.pop() {
        for u in v.uses(ctx) {
            steps += 1;
            if steps > 256 {
                return false;
            }
            let uop = u.user_op();
            let idx = u.find_index(ctx);
            if Operation::is_op::<LoadOp>(uop, ctx) {
                if idx != 0 || st.volatile.contains(uop) {
                    return false;
                }
            } else if Operation::is_op::<StoreOp>(uop, ctx) {
                if idx != 1 || st.volatile.contains(uop) {
                    return false;
                }
            } else if Operation::is_op::<GetElementPtrOp>(uop, ctx)
                || Operation::is_op::<BitcastOp>(uop, ctx)
                || Operation::is_op::<AddrSpaceCastOp>(uop, ctx)
            {
                if idx != 0 || uop.deref(ctx).get_num_results() != 1 {
                    return false;
                }
                let r = uop.deref(ctx).get_result(ctx, 0);
                if !matches!(classify(ctx, r.get_type(ctx)), TyK::Ptr) {
                    return false;
                }
                if seen.insert(r) {
                    work.push(r);
                }
            } else if Operation::is_op::<CallIntrinsicOp>(uop, ctx)
                && let Some(nm) = st.intrinsics.get(uop)
                && match nm.as_str() {
                    "llvm.lifetime.start" | "llvm.lifetime.end" => idx == 1,
                    "llvm.memcpy" | "llvm.memmove" => idx == 0 || idx == 1,
                    "llvm.memset" => idx == 0,
                    _ => false,
                }
            {
                // Lifetime hints and byte-oriented memory intrinsics never
                // observe or require >16-byte alignment on x86-64.
            } else {
                return false;
            }
        }
    }
    true
}

/// `State::region_frozen_op` restricted to one function, in CLIF values.
/// Probes the function's own lowered values: the table is a dense column
/// over every pliron value in the CGU, so walking it once per function was
/// O(functions × CGU values). Hits apply in key-ordinal order — the order
/// the table walk produced — so the per-value lists come out identical.
fn operand_frozen_of(
    st: &State,
    vals: &FxHashMap<Value, Vals>,
    cconst: &FxHashMap<Value, Vals>,
) -> FxHashMap<ir::Value, Vec<(u64, Ptr<BasicBlock>)>> {
    let mut out = FxHashMap::default();
    if st.region_frozen_op.is_empty() {
        return out;
    }
    let mut hits: Vec<(Value, ir::Value)> = Vec::new();
    for (&pv, vs) in vals {
        if let Some(&v) = vs.first()
            && st.region_frozen_op.get(pv).is_some()
        {
            hits.push((pv, v));
        }
    }
    for (&pv, vs) in cconst {
        if !vals.contains_key(&pv)
            && let Some(&v) = vs.first()
            && st.region_frozen_op.get(pv).is_some()
        {
            hits.push((pv, v));
        }
    }
    hits.sort_unstable_by_key(|&(pv, _)| pv.uid());
    for (pv, v) in hits {
        out.entry(v)
            .or_insert_with(Vec::new)
            .extend_from_slice(&st.region_frozen_op[pv]);
    }
    out
}

/// `State::region_nn_op` in CLIF values: each recorded operand's masked
/// leaves -> the regions inside which they are non-null (`Pipe::region_nn`).
fn region_nn_of(
    st: &State,
    vals: &FxHashMap<Value, Vals>,
    cconst: &FxHashMap<Value, Vals>,
) -> FxHashMap<ir::Value, Vec<Ptr<BasicBlock>>> {
    let mut out: FxHashMap<ir::Value, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    if st.region_nn_op.is_empty() {
        return out;
    }
    let mut hits: Vec<(Value, &Vals)> = Vec::new();
    for (&pv, vs) in vals.iter().chain(cconst.iter().filter(|(k, _)| !vals.contains_key(*k))) {
        if st.region_nn_op.get(pv).is_some() {
            hits.push((pv, vs));
        }
    }
    hits.sort_unstable_by_key(|&(pv, _)| pv.uid());
    for (pv, vs) in hits {
        for &(mask, r) in &st.region_nn_op[pv] {
            for (k, &v) in vs.iter().enumerate().take(64) {
                if mask & (1 << k) != 0 {
                    out.entry(v).or_default().push(r);
                }
            }
        }
    }
    out
}

/// Recover the scratch tables from a finished `FnLower`, clearing them
/// for the next function — a macro rather than a `&mut FnLower` method
/// because `fl.b.finalize`/`fl.lifetimes` leave `fl` partially moved.
/// Call after all post-lower reads of `fl.vals`/`fl.cconst`.
macro_rules! retake_scratch {
    ($scratch:expr, $fl:expr, $($f:ident),+ $(,)?) => {$(
        $scratch.$f = std::mem::take(&mut $fl.$f);
        $scratch.$f.clear();
    )+};
}

#[derive(Clone, Copy)]
enum Sym {
    F(FuncId, TypeHandle),
    D(DataId, bool),
}

/// Set when the target ABI leaves the upper bits of narrow return values
/// unspecified (x86-64 SysV: only `%al`/`%ax` are significant, and neither
/// LLVM nor gcc/clang callers rely on more), so callees needn't extend them
/// (`PLIRON_RET_NOEXT`).
pub static RET_NOEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Cranelift implements `StructArgument` (byval) only on x86-64: arm64
/// panics on it, and on Windows the caller's copy-out calls `memcpy` with
/// argument registers picked from the *callee signature's* convention —
/// `Tail` means SysV order (rdi/rsi/rdx) while the win64 `memcpy` is
/// fastcall (rcx/rdx/r8), so the copy writes through a garbage pointer
/// (`machinst::abi::gen_call_args` → `CallConv::for_libcall` with
/// `libcall_call_conv = isa_default`). `lower_module` clears this for
/// such targets, and a byval argument (rustc's `IndirectMode::OnStack`,
/// e.g. the `extern "tail"` ABI's large aggregates) is then passed as a
/// plain pointer, like every other indirect argument — both ends are
/// pliron code, and rustc already hands the callee its own copy for
/// by-move indirect args.
// r[impl clif.lower.byval]
static STRUCT_ARG_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

// r[impl clif.lower.ext]
pub fn make_sig(ctx: &Context, fn_ty: TypeHandle, exts: &Exts, cc: CallConv) -> Signature {
    let TyK::Func(ret, args, var_arg) = classify(ctx, fn_ty) else {
        panic!("not a function type")
    };
    let mut sig = Signature::new(cc);
    // Both ends of a tail-CC call are our code and Cranelift never trusts the
    // upper bits of narrow values, so the platform ABI's extension is waste.
    let noext = cc == CallConv::Tail && crate::pass_enabled("PLIRON_TAILCC_NOEXT");
    let apply = |p: AbiParam, e: ArgExt, t: ClType| match e {
        ArgExt::SRet => AbiParam::special(t, ArgumentPurpose::StructReturn),
        // Cranelift requires StructArgument size to be a multiple of the
        // 8-byte stack slot; pad to match SysV stack-arg placement. Above
        // a sane ceiling (huge `repr(align)` types exceed Cranelift's
        // implementation limits) drop the marker and pass the leaves.
        ArgExt::ByVal(n) => {
            // Cranelift 0.138 rejects StructArgument in `return_call`
            // lowering (`debug_assert!(!is_tail_call)` in the copy path:
            // the copies target the caller's incoming argument area, which
            // a tail call has no frame for). Byval arguments of tail-cc
            // signatures pass as plain pointers instead, exactly the
            // aarch64/Windows behavior — both ends are pliron code, and
            // rustc already hands the callee its own copy for by-move
            // indirect args.
            if n <= (1 << 20)
                && cc != CallConv::Tail
                && STRUCT_ARG_OK.load(std::sync::atomic::Ordering::Relaxed)
            {
                AbiParam::special(t, ArgumentPurpose::StructArgument(n.next_multiple_of(8)))
            } else {
                p
            }
        }
        ArgExt::Zext | ArgExt::Sext if noext => p,
        ArgExt::Zext if t.is_int() && t.bits() < 32 => p.uext(),
        ArgExt::Sext if t.is_int() && t.bits() < 32 => p.sext(),
        _ => p,
    };
    for (i, a) in args.iter().enumerate() {
        let lv = leaves(ctx, *a);
        let e = exts.params.get(i).copied().unwrap_or_default();
        let single = lv.len() == 1;
        for (_, t) in lv {
            let p = AbiParam::new(t);
            sig.params.push(if single { apply(p, e, t) } else { p });
        }
    }
    if var_arg {
        // C-variadic definitions: callers pass the variadic args packed in a
        // buffer whose address arrives as one extra pointer parameter.
        sig.params.push(AbiParam::new(if crate::types::ptr32() {
            clt::I32
        } else {
            clt::I64
        }));
    }
    let lv = leaves(ctx, ret);
    let single = lv.len() == 1;
    let ret_ext = match exts.ret {
        ArgExt::Zext | ArgExt::Sext if RET_NOEXT.load(std::sync::atomic::Ordering::Relaxed) => {
            ArgExt::default()
        }
        e => e,
    };
    for (_, t) in lv {
        let p = AbiParam::new(t);
        sig.returns
            .push(if single { apply(p, ret_ext, t) } else { p });
    }
    sig
}

/// Local, non-variadic functions whose address never escapes and that are
/// never invoked: only called directly from this module, so they may use Cranelift's `tail` ABI (up to
/// 8 int + 8 float return registers instead of SysV's 2+2).
// r[impl front.abi.internal]
// r[impl clif.lower.tailcc]
pub fn internal_fns(ctx: &Context, st: &State) -> rustc_hash::FxHashSet<String> {
    internal_fns_with(ctx, st, None)
}

/// `internal_fns` with `address_taken(ctx, st)` already computed, when the
/// caller has it for the same IR.
fn internal_fns_with(
    ctx: &Context,
    st: &State,
    taken: Option<rustc_hash::FxHashSet<String>>,
) -> rustc_hash::FxHashSet<String> {
    use rustc_hash::FxHashSet;
    if !crate::pass_enabled("PLIRON_TAILCC") {
        return FxHashSet::default();
    }
    let mut taken = taken.unwrap_or_else(|| address_taken(ctx, st));
    // A `try_call` into a tail-CC callee clobbers every register, so callees
    // reached by an invoke keep the platform ABI.
    taken.extend(
        st.invokes
            .keys()
            .filter_map(|op| crate::inline::direct_callee(ctx, st, op))
            .cloned(),
    );
    st.funcs
        .iter()
        .filter(|(n, f)| {
            f.linkage == Linkage::Local
                && !taken.contains(n.as_str())
                && !st.xdedup_cands.contains_key(n.as_str())
                && !matches!(classify(ctx, f.ty), TyK::Func(_, _, true))
                && has_body(ctx, f.op)
        })
        .map(|(n, _)| n.clone())
        .collect()
}

/// A function whose Rust ABI is `extern "tail"` must be `CallConv::Tail`
/// even when it is not internal (exported, imported, address-taken, or
/// reached by an invoke) — its convention is fixed by the source ABI,
/// unlike `internal_fns`, which merely elects our faster internal ABI.
/// aarch64 still keeps sret fns on the platform ABI: its tail CC has no
/// StructReturn (same carve-out as `lower_module`).
// r[impl clif.lower.tailcc.except]
fn is_tail_fn(
    triple: &target_lexicon::Triple,
    f: &crate::iropt::state::FuncInfo,
) -> bool {
    f.tail_cc
        && !(matches!(triple.architecture, target_lexicon::Architecture::Aarch64(_))
            && f.exts.params.contains(&crate::context::ArgExt::SRet))
}

/// Profiler hook, shared with the codegen worker threads.
pub trait Prof: Send + Sync {
    /// Guard for phase/step `nm` (optionally per function `arg`).
    fn activity(&self, _nm: &'static str, _arg: Option<&str>) -> Box<dyn Send + '_> {
        Box::new(())
    }
}

/// What lowering needs from its embedder: rustc's `Session`, or a JIT.
pub trait Host {
    fn prof(&self) -> Arc<dyn Prof>;
    /// Clean user-facing error (capacity limits), not an ICE.
    fn fatal(&self, msg: String) -> ! {
        panic!("{msg}")
    }
    /// x86-64 `sse4.2` (`pcmpgtq`) is available.
    fn sse42(&self) -> bool {
        false
    }
}

/// Default host: no profiler, panicking `fatal`, baseline x86-64.
pub struct NoHost;
impl Prof for NoHost {}
impl Host for NoHost {
    fn prof(&self) -> Arc<dyn Prof> {
        Arc::new(NoHost)
    }
}

/// (name, bytes, align, relocs, writable, used, section name, linkage)
type CustomSec = (
    String,
    Vec<u8>,
    u64,
    Vec<(u64, String, i64)>,
    bool,
    bool,
    String,
    Linkage,
);

/// Result of [`lower_module`]: everything defined in the module, plus the
/// pieces only an object file can carry.
pub struct Lowered {
    pub eh: crate::eh::UnwindContext,
    ids: FxHashMap<String, Sym>,
    verbatim_syms: Vec<String>,
    custom_secs: Vec<CustomSec>,
    hot_asm: String,
    va_asm: String,
    /// `-g`: each defined function's srcloc ranges (`State::dbg`).
    pub dbg_fns: Vec<crate::dwarf::FnLines>,
    /// `-g` with `PLIRON_LOWERFREE_DBG`: [`dbg_const_pieces`], computed
    /// before the `Context` it reads was released.
    dbg_consts: Option<FxHashMap<u32, u64>>,
    /// `PLIRON_MERGEFN`: `(alias, target)`, a function whose body is
    /// identical to `target`'s, emitted as a second symbol on it
    /// (`ObjectModule::define_function_alias`, after `lower_module`).
    pub aliases: Vec<(FuncId, FuncId)>,
}

impl Lowered {
    /// The module function declared for symbol `n`.
    pub fn func_id(&self, n: &str) -> Option<FuncId> {
        match self.ids.get(n)? {
            Sym::F(id, _) => Some(*id),
            Sym::D(..) => None,
        }
    }

    /// Assembly the module still needs (`asm!`, hot thunks, va trampolines):
    /// object emitters splice it in, a JIT must provide these symbols itself
    /// or reject the module.
    pub fn pending_asm(&self, st: &State, _macho: bool) -> String {
        format!("{}\n{}\n{}", st.asm, self.hot_asm, self.va_asm)
    }
}

/// `FuncId` index -> declared symbol for `func`'s namespace-0
/// `user_named_funcs` (skipped where a name can't be resolved — rare:
/// every referenced decl exists by emit time). The step cache keys
/// those indices by symbol and remaps replayed variants into another
/// CGU's numbering.
fn uen_syms_of(m: &dyn Module, func: &ir::Function) -> FxHashMap<u32, String> {
    // The map only feeds cache keys — empty means "no table" and is
    // what every cache-off run would build anyway.
    if !pliron_clif_opt::stepcache::cache_on() {
        return FxHashMap::default();
    }
    let decls = m.declarations();
    let n_decl = decls.get_functions().count() as u32;
    func.params
        .user_named_funcs()
        .values()
        .filter(|n| n.namespace == 0 && n.index < n_decl)
        .filter_map(|n| {
            decls
                .get_function_decl(FuncId::from_u32(n.index))
                .name
                .clone()
                .map(|s| (n.index, s))
        })
        .collect()
}

/// `PLIRON_CORPUS` (`Pipe::corpus_syms`): the symbol behind every
/// external name of `func`, callees and data, and the bytes of the
/// immutable data among them with a known initializer of at most
/// `CORPUS_IMAGE_MAX` bytes (what `constload` folds loads from),
/// relocations included. `None` when no corpus is recorded.
fn corpus_syms_of(
    m: &dyn Module,
    ctx: &Context,
    st: &State,
    func: &ir::Function,
    undef: Vec<ir::Value>,
) -> Option<Box<pliron_clif_opt::diffcheck::Syms>> {
    use pliron_clif_opt::diffcheck::{DataImage, Reloc, Syms};
    const CORPUS_IMAGE_MAX: u64 = 4096;
    if !crate::env_set("PLIRON_CORPUS") {
        return None;
    }
    let decls = m.declarations();
    let (n_fn, n_data) = (
        decls.get_functions().count() as u32,
        decls.get_data_objects().count() as u32,
    );
    // `st`'s names keep LLVM's `\x01` marker, the module's do not.
    let global = |sym: &str| st.globals.get(sym).or_else(|| st.globals.get(&format!("\u{1}{sym}")));
    let mut out = Syms { undef, ..Syms::default() };
    for n in func.params.user_named_funcs().values() {
        let text = format!("u{}:{}", n.namespace, n.index);
        match n.namespace {
            0 if n.index < n_fn => {
                if let Some(s) = decls.get_function_decl(FuncId::from_u32(n.index)).name.clone() {
                    let f = st.funcs.get(&s).or_else(|| st.funcs.get(&format!("\u{1}{s}")));
                    if let Some(sz) = f.map(|f| f.exts.sret_size).filter(|&z| z > 0) {
                        out.sret.insert(s.clone(), sz);
                    }
                    out.names.insert(text, s);
                }
            }
            1 if n.index < n_data => {
                let Some(sym) = decls.get_data_decl(DataId::from_u32(n.index)).name.clone() else {
                    continue;
                };
                if let Some(g) = global(&sym)
                    && let (Some(init), false, false) = (g.init, g.mutable, g.tls)
                {
                    let (size, _) = size_align(ctx, init.get_type(ctx));
                    if size <= CORPUS_IMAGE_MAX {
                        let mut bytes = vec![0u8; size as usize];
                        let mut relocs = Vec::new();
                        write_const(ctx, st, init, 0, &mut bytes, &mut relocs);
                        let relocs = relocs
                            .into_iter()
                            .map(|(off, s, addend)| Reloc {
                                off: off as u32,
                                func: st.funcs.get(&s).is_some(),
                                sym: crate::obj_sym(&s).to_string(),
                                addend,
                            })
                            .collect();
                        out.data.insert(sym.clone(), DataImage { bytes, relocs });
                    }
                } else if let Some(b) = st.extern_bytes.get(&sym)
                    && b.len() as u64 <= CORPUS_IMAGE_MAX
                {
                    out.data.insert(sym.clone(), DataImage { bytes: b.to_vec(), relocs: Vec::new() });
                }
                out.names.insert(text, sym);
            }
            _ => {}
        }
    }
    Some(Box::new(out))
}

/// The pliron `Context` handed to [`lower_to_object`]: borrowed, or owned
/// through a slot so `PLIRON_LOWERFREE` can drop it once phase (A) has
/// lowered every function (see [`lowerfree`]).
pub enum CtxSlot<'c> {
    Ref(&'c Context),
    Own(&'c mut Option<Context>),
}

impl CtxSlot<'_> {
    pub fn get(&self) -> &Context {
        match self {
            CtxSlot::Ref(c) => c,
            CtxSlot::Own(o) => o.as_ref().expect("pliron Context used after LOWERFREE released it"),
        }
    }

    /// Drop an owned `Context` (a borrowed one stays with its owner).
    fn release(&mut self) {
        if let CtxSlot::Own(o) = self {
            **o = None;
        }
    }
}

/// `PLIRON_LOWERFREE=1`: a CGU's lowering keeps only what phase (B)/(C)
/// read. The pliron `Context` is dropped as soon as phase (A) has lowered
/// every function (data initializers are serialized first), instead of
/// staying resident until the object is written while the shared fn pool
/// drains; and a compiled `FnJob` sheds its CLIF body and lowering facts,
/// keeping only the code, the external-name table its relocations
/// resolve through, and its stats. No `-g` (the DWARF writer reads both
/// afterwards). On wasm ([`lower_clif_wasm`]) the `Context` goes at the
/// same point — the emitter serialized its link section and custom
/// sections beforehand — and a job sheds its facts but keeps the
/// optimized CLIF the waffle translation reads. Only frees: the object
/// bytes are unchanged (docs/determinism.md R3).
// r[impl par.mem.lowerfree]
/// `PLIRON_RETNN=1`: rustc's `nonnull` return attributes become facts on
/// call results (opt-in until measured; see `FuncInfo::ret_nonnull`).
static RETNN: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_RETNN", "1"));
/// rustc's facts (`pliron_ir_opt::facts`), each consumer opt-in.
static DISJOINT_ADD: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_DISJOINT_ADD", "1"));
static EXACT_DIV: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_EXACT_DIV", "1"));
// `PLIRON_A64_ISB=1`: `llvm.aarch64.isb` is the CLIF op `a64_isb`.
static A64_ISB: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_A64_ISB", "1"));
static COLD_SWITCH: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_COLD_SWITCH", "1"));
static TRUNC_FLAGS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_TRUNC_FLAGS", "1"));
/// Record rustc's load ranges and no-wrap flags for `ranges::Ranges`
/// (`pliron_clif_opt::vfacts`).
static VFACTS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_VFACTS", "1"));
/// Under `PLIRON_VFACTS`: `PLIRON_VFACTS_RANGE=0` / `PLIRON_VFACTS_NW=0`
/// leave out the load ranges / the no-wrap flags (bisecting).
static VFACTS_RANGE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| *VFACTS && !crate::env_is("PLIRON_VFACTS_RANGE", "0"));
static VFACTS_NW: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| *VFACTS && !crate::env_is("PLIRON_VFACTS_NW", "0"));
/// Opt-in (`PLIRON_LOOPIDIOM_NUW=1`): record `gep nuw` pointer `iadd` results
/// into `vfacts.gep_nuw` so `loopidiom::trips_ptr` can drop redundant
/// wraparound guards without waking `vrp`/`ranges`.
static LOOPIDIOM_NUW: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| crate::env_is("PLIRON_LOOPIDIOM_NUW", "1"));

fn lowerfree() -> bool {
    crate::env_is("PLIRON_LOWERFREE", "1")
}

/// `PLIRON_LOWERFREE_DBG` (default on since 2026-12-23, `=0` off):
/// `LOWERFREE` in a `-g` native build too (see `lower_module`). Object
/// bytes are unchanged.
fn lowerfree_dbg() -> bool {
    crate::env_is("PLIRON_LOWERFREE_DBG", "1")
}

/// `PLIRON_FMINMAX` (default on, `=0` off): `llvm.minnum`/`llvm.maxnum` on
/// f32/f64 (and per native leaf on vectors) lower inline as `fmin`/`fmax` plus
/// NaN selects instead of one `fminf`/`fmaxf` libcall per lane.
pub fn fminmax_on() -> bool {
    crate::env_is("PLIRON_FMINMAX", "1")
}

/// A CFG edge to a block that dominates its source: the function loops.
fn has_back_edge(f: &ir::Function) -> bool {
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(f, &cfg);
    f.layout.blocks().any(|b| {
        cfg.succ_iter(b).any(|s| dt.block_dominates(s, b))
    })
}

// r[impl native.obj.writer]
// r[impl native.obj.order]
// r[impl native.obj.sections]
pub fn lower_to_object(
    unwind: bool,
    hot: bool,
    ctx: CtxSlot<'_>,
    st: &mut State,
    isa: Arc<dyn TargetIsa>,
    name: &str,
    host: &dyn Host,
) -> Vec<u8> {
    lower_to_object_with_eh(unwind, true, hot, ctx, st, isa, name, host)
}

/// Emit an object destined for an in-memory JIT loader whose module cannot
/// unwind (e.g. CubeCL CPU kernels). Skips System V `__eh_frame` / COFF
/// `.pdata` emission and `ARM64_RELOC_SUBTRACTOR` relocations completely.
/// Native non-JIT callers use [`lower_to_object`], which keeps `emit_eh = true`.
pub fn lower_to_jit_object(
    hot: bool,
    ctx: CtxSlot<'_>,
    st: &mut State,
    isa: Arc<dyn TargetIsa>,
    name: &str,
    host: &dyn Host,
) -> Vec<u8> {
    let arch = isa.triple().architecture;
    cranelift_codegen::pliron_set_aarch64_target(matches!(
        arch,
        target_lexicon::Architecture::Aarch64(_)
    ));
    cranelift_codegen::pliron_set_x64_target(arch == target_lexicon::Architecture::X86_64);
    lower_to_object_with_eh(false, false, hot, ctx, st, isa, name, host)
}

#[allow(clippy::too_many_arguments)]
pub fn lower_to_object_with_eh(
    unwind: bool,
    emit_eh: bool,
    hot: bool,
    ctx: CtxSlot<'_>,
    st: &mut State,
    isa: Arc<dyn TargetIsa>,
    name: &str,
    host: &dyn Host,
) -> Vec<u8> {
    let mut b = ObjectBuilder::new(isa.clone(), name.to_string(), default_libcall_names()).unwrap();
    // Mach-O symbols index sections with a u8 (max 255): per-symbol sections
    // overflow, and Mach-O already strips dead code via subsections-at-symbols.
    let macho = isa.triple().binary_format == target_lexicon::BinaryFormat::Macho;
    b.per_function_section(!macho);
    b.per_data_object_section(!macho);
    let mut m = ObjectModule::new(b);
    let mut ctx = ctx;
    let lw = lower_module_with_eh(&mut m, unwind, emit_eh, hot, &mut ctx, st, &isa, name, host);
    for &(alias, target) in &lw.aliases {
        m.define_function_alias(alias, target)
            .unwrap_or_else(|e| panic!("merged function alias: {e}"));
    }
    let mut product = m.finish();
    let asm = lw.pending_asm(st, macho);
    let Lowered {
        eh,
        ids,
        verbatim_syms,
        custom_secs,
        dbg_fns,
        dbg_consts,
        ..
    } = lw;
    // `\x01name` is LLVM's no-mangle marker: `obj_sym` already removed it at
    // declaration, so the stored name is `name` or `_name` — drop the
    // platform prefix (e.g. `_`) that add_symbol prepended.
    let prefix = product.object.mangling().global_prefix();
    for n in &verbatim_syms {
        let sid = product
            .object
            .symbol_id(crate::obj_sym(n).as_bytes())
            .unwrap_or_else(|| panic!("verbatim symbol {n:?}"));
        let name = &mut product.object.symbol_mut(sid).name;
        if let Some(p) = prefix
            && name.starts_with(&[p])
        {
            name.remove(0);
        }
    }
    if !custom_secs.is_empty() {
        emit_merged_custom_sections(&mut product.object, custom_secs);
    }
    // PLIRON_CRTFREE: the bookkeeping module emits the CRT/TLS statics; the
    // remaining piece is making the linker pull the CRT import libraries —
    // /defaultlib:msvcrt is already on rustc's line, so advertise the rest
    // via .drectve. Opt-in (rust-lld + mkwinlibs only): a stock `link.exe`
    // resolves ucrtbase from the SDK, not our synthesized lib.
    if isa.triple().binary_format == target_lexicon::BinaryFormat::Coff
        && pliron_cfg::env_is("PLIRON_CRTFREE", "1")
    {
        let s =
            product
                .object
                .add_section(vec![], b".drectve".to_vec(), object::SectionKind::Linker);
        product.object.append_section_data(
            s,
            b" /DEFAULTLIB:ucrtbase /DEFAULTLIB:vcruntime140 ",
            1,
        );
    }
    eh.emit(&mut product);
    // `PLIRON_DWARF=0`: drop the debug sections (the -g tables still build).
    let dbg = st.dbg.as_deref().filter(|_| pliron_cfg::pass_enabled("PLIRON_DWARF"));
    let dwarf = dbg.is_some();
    if let Some(d) = dbg {
        // The frame pointer's DWARF number: x29 / rbp.
        let fp = match isa.triple().architecture {
            target_lexicon::Architecture::X86_64 => 6,
            _ => 29,
        };
        let consts = dbg_consts.unwrap_or_else(|| dbg_const_pieces(ctx.get(), st));
        // Statics: their data symbols, when this object defines them.
        let gsyms: Vec<Option<object::write::SymbolId>> = d
            .globals
            .iter()
            .map(|g| match ids.get(&g.sym) {
                Some(Sym::D(id, _)) => Some(product.data_symbol(*id)),
                _ => None,
            })
            .collect();
        crate::dwarf::emit(&mut product, d, &dbg_fns, fp, &consts, &gsyms);
    }
    for (alias, target, weak) in &st.aliases {
        let tsym = match ids.get(target).copied() {
            Some(Sym::F(id, _)) => product.function_symbol(id),
            Some(Sym::D(id, _)) => product.data_symbol(id),
            None => continue,
        };
        let t = product.object.symbol(tsym);
        let (value, size, kind, section) = (t.value, t.size, t.kind, t.section);
        if !matches!(section, object::write::SymbolSection::Section(_)) {
            continue;
        }
        let scope = match t.scope {
            object::SymbolScope::Compilation => object::SymbolScope::Linkage,
            s => s,
        };
        let obj = &mut product.object;
        let id = obj.symbol_id(alias.as_bytes()).unwrap_or_else(|| {
            obj.add_symbol(object::write::Symbol {
                name: alias.as_bytes().to_vec(),
                value: 0,
                size: 0,
                kind,
                scope,
                weak: *weak,
                section: object::write::SymbolSection::Undefined,
                flags: object::SymbolFlags::None,
            })
        });
        let s = obj.symbol_mut(id);
        (s.value, s.size, s.kind, s.scope, s.weak, s.section) =
            (value, size, kind, scope, *weak, section);
    }
    if !asm.trim().is_empty() {
        let x86 = isa.triple().architecture == target_lexicon::Architecture::X86_64;
        crate::objmerge::assemble_into(&mut product.object, &asm, x86);
    }
    if let Some(p) = &st.lto_payload {
        crate::objmerge::add_lto_section(&mut product.object, p);
    }
    // MSVC `link.exe /DEBUG` hangs when handed a 0-section COFF object (e.g.,
    // an empty CGU after `PLIRON_REPART=affinity` coalesces all roots into
    // other slots). `section_id` is idempotent and ensures at least `.text`.
    if isa.triple().binary_format == target_lexicon::BinaryFormat::Coff {
        let _ = product.object.section_id(object::write::StandardSection::Text);
    }
    let mut bytes = product.emit().unwrap();
    if macho && dwarf {
        crate::dwarf::fix_macho_text_addrs(&mut bytes);
    }
    bytes
}

/// A function's pliron→CLIF lower output plus everything the CLIF
/// pipeline and cranelift compile need. Jobs are independent:
/// phase (B) runs them on the shared worker pool.
// r[impl clif.lower.facts]
struct FnJob {
    name: String,
    id: FuncId,
    /// `-g`: variable slots' pieces, for slotprom (`dbglabel::DbgSlots`).
    dbg_slots: pliron_clif_opt::dbglabel::DbgSlots,
    /// `-g` with `PLIRON_LOWERFREE_DBG`: [`dbg_slot_vars`], taken before
    /// [`FnJob::shed`] drops the CLIF body it reads.
    dbg_vars: Option<Vec<(u32, i64)>>,
    /// Minimum alignment of the definition in bytes (`State::fn_align`:
    /// `#[rustc_align]`, which rustc also applies to shims), 0 = none.
    align: u64,
    func: ir::Function,
    nonnull: FxHashSet<ir::Value>,
    vfacts: pliron_clif_opt::vfacts::VFacts,
    derived: pliron_clif_opt::vmap::VMap<ir::Value>,
    frozen: FxHashMap<ir::Value, u64>,
    noalias: FxHashSet<ir::Value>,
    scoped_na: FxHashSet<ir::Value>,
    deref: FxHashMap<ir::Value, (u64, bool)>,
    nowrite: FxHashMap<FuncRef, bool>,
    call_frozen: FxHashMap<FuncRef, u64>,
    nounwind: FxHashSet<FuncRef>,
    scoped: FxHashMap<ir::Inst, Ptr<BasicBlock>>,
    invariant: FxHashSet<ir::Inst>,
    operand_frozen: FxHashMap<ir::Value, Vec<(u64, Ptr<BasicBlock>)>>,
    /// See `Pipe::region_nn`.
    region_nn: FxHashMap<ir::Value, Vec<Ptr<BasicBlock>>>,
    /// Dense gate for `Pipe::carry_one`'s fact probes — re-seeded
    /// from the tables at each `Pipe` construction.
    fact_bits: cranelift_codegen::entity::SecondaryMap<ir::Value, u8>,
    block_region: FxHashMap<ir::Block, Ptr<BasicBlock>>,
    // PGO: CLIF block -> executed count (from st.prof_bcount via
    // block_region); CLIF passes read it through Pipe.prof.
    prof: FxHashMap<ir::Block, u64>,
    lifetimes: Vec<(Vec<ir::StackSlot>, Option<ir::Inst>, ir::Block, bool)>,
    nocap: FxHashMap<(ir::Inst, u32), u64>,
    wclean: FxHashSet<(ir::Inst, u32)>,
    /// `FuncId` index -> declared symbol for the fn's namespace-0
    /// `user_named_funcs` — the step cache keys those indices by
    /// symbol and remaps replayed variants across CGUs.
    uen_syms: FxHashMap<u32, String>,
    /// `PLIRON_CORPUS`: see `Pipe::corpus_syms`.
    corpus_syms: Option<Box<pliron_clif_opt::diffcheck::Syms>>,
    /// The CGU's read-only inputs, Arc'd so a job can ride the global
    /// pool without borrowing anything off the producer thread.
    sh: Arc<JobShared>,
    stats: crate::pipeline::Stats,
    err: Option<cranelift_codegen::CodegenError>,
    code: Option<cranelift_codegen::CompiledCode>,
    dump: bool,
    /// `st.dead_unopt` member: minimal (`Gate::Always`) pipeline.
    unopt: bool,
    /// `PLIRON_FASTCC` second phase (`fastcc_compile`): `run_job` only
    /// compiles the parked CLIF, with these callee sets installed.
    fcc: Option<FccJob>,
    /// Per-function extra `#[target_feature]` bitmask (`FuncInfo::target_features`).
    target_features: u64,
    /// `PLIRON_MEMFAST_LEAF`: the CGU's leaf copy helper, set between the
    /// FASTCC phases when the CGU defines it; phase 2 then rewrites.
    copyleaf: Option<FuncId>,
    /// `PLIRON_MEMFAST_LEAF`: sites phase 1 found that check.
    copyleaf_n: u32,
}

/// One function's `PLIRON_FASTCC` compile: in, the clobber sets of its
/// direct callees; out, the registers its own code may write.
struct FccJob {
    callees: Vec<((u32, u32), cranelift_codegen::PlironRegSet)>,
    written: Option<cranelift_codegen::PlironRegSet>,
}

impl FnJob {
    /// After a successful native compile: drop the CLIF body (phase (C)
    /// reads only `func.params`, the external-name table relocations
    /// resolve through) and every lowering-fact table (pipeline inputs).
    fn shed(&mut self, params: ir::function::FunctionParameters) {
        self.func = ir::Function::new();
        self.func.params = params;
        self.shed_facts();
    }

    /// After the pipeline: drop every lowering-fact table (pipeline
    /// inputs). The wasm path keeps `func`, the optimized CLIF the waffle
    /// emitter translates, and sheds only these.
    fn shed_facts(&mut self) {
        self.dbg_slots = Default::default();
        self.nonnull = Default::default();
        self.vfacts = Default::default();
        self.derived = Default::default();
        self.frozen = Default::default();
        self.noalias = Default::default();
        self.scoped_na = Default::default();
        self.deref = Default::default();
        self.nowrite = Default::default();
        self.call_frozen = Default::default();
        self.nounwind = Default::default();
        self.scoped = Default::default();
        self.invariant = Default::default();
        self.operand_frozen = Default::default();
        self.region_nn = Default::default();
        self.fact_bits = Default::default();
        self.block_region = Default::default();
        self.prof = Default::default();
        self.lifetimes = Default::default();
        self.nocap = Default::default();
        self.wclean = Default::default();
        self.uen_syms = Default::default();
        self.corpus_syms = None;
    }

    /// A job carrying a prebuilt body and no lowering facts.
    fn stub(name: String, id: FuncId, func: ir::Function, sh: Arc<JobShared>) -> Self {
        FnJob {
            name,
            id,
            dbg_slots: Default::default(),
            dbg_vars: None,
            align: 0,
            func,
            nonnull: FxHashSet::default(),
            vfacts: Default::default(),
            derived: pliron_clif_opt::vmap::VMap::default(),
            frozen: FxHashMap::default(),
            noalias: FxHashSet::default(),
            scoped_na: FxHashSet::default(),
            deref: FxHashMap::default(),
            nowrite: FxHashMap::default(),
            call_frozen: FxHashMap::default(),
            nounwind: FxHashSet::default(),
            scoped: FxHashMap::default(),
            invariant: FxHashSet::default(),
            operand_frozen: FxHashMap::default(),
            region_nn: FxHashMap::default(),
            fact_bits: cranelift_codegen::entity::SecondaryMap::new(),
            block_region: FxHashMap::default(),
            prof: FxHashMap::default(),
            lifetimes: Vec::new(),
            nocap: FxHashMap::default(),
                    wclean: FxHashSet::default(),
            uen_syms: FxHashMap::default(),
            corpus_syms: None,
            sh,
            stats: crate::pipeline::Stats::default(),
            err: None,
            code: None,
            dump: false,
            unopt: true,
            fcc: None,
            target_features: 0,
            copyleaf: None,
            copyleaf_n: 0,
        }
    }
}

/// Symbols a constant's bytes relocate against (what `write_const`
/// records as relocs), without materializing the bytes.
fn const_syms<'a>(st: &'a State, v: Value, out: &mut FxHashSet<&'a str>) {
    match st.consts.get(v) {
        Some(ConstVal::Sym { sym, .. }) => {
            out.insert(sym.as_str());
        }
        Some(ConstVal::Agg(elems)) => {
            for &e in elems {
                const_syms(st, e, out);
            }
        }
        _ => {}
    }
}

/// The wasm default of one verifier run after the pipeline
/// (`PLIRON_VERIFY=0` off). See the check in `run_job`.
static WASM_VERIFY: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| crate::env_get("PLIRON_VERIFY").as_deref() != Some("0"));

/// Read-only inputs shared by every job in phase (B). Fully owned
/// (`'static`): the global fn pool drains jobs from all live CGUs, so
/// nothing may borrow the producing CGU's stack.
struct JobShared {
    /// `-g`: functions carry source locations (see `dbg_const_srclocs`).
    dbg: bool,
    isa: Arc<dyn TargetIsa>,
    /// Derived per-function `TargetIsa`s keyed by `tf::isa_key(...)` for
    /// functions with extra `#[target_feature]` attributes beyond the crate
    /// baseline. Empty in CGUs with no per-function target features.
    fn_isas: FxHashMap<u64, Arc<dyn TargetIsa>>,
    /// `State::target`, handed on to every job's `Pipe`.
    target: crate::target::Target,
    tcfg: TargetFrontendConfig,
    simd: bool,
    x64: bool,
    cmp64: bool,
    has_eh: bool,
    verify_env: bool,
    verify_full_env: bool,
    fn_flags: crate::pipeline::FnFlags,
    region_parent: crate::context::ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    prof: Arc<dyn Prof>,
    /// FuncId-indexed symbol table for `PLIRON_CORPUS` name maps.
    fn_names: Vec<String>,
    /// wasm (`lower_clif_wasm`): pipeline only — the optimized CLIF goes
    /// back in `FnJob::func` for the waffle emitter, no Cranelift compile.
    wasm: bool,
    /// `PLIRON_LOWERFREE` (no `-g`): a compiled job keeps only what phase
    /// (C) reads (see [`FnJob::shed`]); a wasm job keeps only its CLIF
    /// ([`FnJob::shed_facts`]).
    shed: bool,
    /// See `Pipe::const_tables`.
    const_tables: FxHashMap<u32, Arc<[u8]>>,
    /// `PLIRON_FASTCC=1`: `run_job` stops after the CLIF pipeline; the
    /// Cranelift compile runs callee-first in [`fastcc_compile`].
    fastcc: bool,
}

impl JobShared {
    /// Effective `TargetIsa` for a function with extra `target_features` mask.
    fn fn_isa(&self, mask: u64) -> &dyn TargetIsa {
        if mask == 0 || self.fn_isas.is_empty() {
            return &*self.isa;
        }
        let arch = self.isa.triple().architecture;
        let x64 = arch == target_lexicon::Architecture::X86_64;
        let aarch64 = matches!(arch, target_lexicon::Architecture::Aarch64(_));
        let vex_ok = !crate::env_is("PLIRON_X64_VEX", "0");
        let key = crate::iropt::state::tf::isa_key(mask, x64, aarch64, vex_ok);
        self.fn_isas.get(&key).map_or(&*self.isa, |i| &**i)
    }
}

/// Build per-function `TargetIsa`s for every distinct non-zero extra feature
/// mask present in `st.funcs`, preserving all base flags from `isa`.
fn build_fn_isas(
    isa: &Arc<dyn TargetIsa>,
    st: &State,
) -> FxHashMap<u64, Arc<dyn TargetIsa>> {
    use cranelift_codegen::settings::Configurable;
    let mut out = FxHashMap::default();
    if crate::env_is("PLIRON_TF_ISA", "0") {
        return out;
    }
    let arch = isa.triple().architecture;
    let x64 = arch == target_lexicon::Architecture::X86_64;
    let aarch64 = matches!(arch, target_lexicon::Architecture::Aarch64(_));
    let vex_ok = !crate::env_is("PLIRON_X64_VEX", "0");
    if !x64 && !aarch64 {
        return out;
    }
    for f in st.funcs.values() {
        let key = crate::iropt::state::tf::isa_key(f.target_features, x64, aarch64, vex_ok);
        if key == 0 || out.contains_key(&key) {
            continue;
        }
        let Ok(mut b) = cranelift_codegen::isa::lookup(isa.triple().clone()) else {
            continue;
        };
        for v in isa.isa_flags() {
            let _ = b.set(v.name, &v.value_string());
        }
        for flag in crate::iropt::state::tf::clif_flags(key, x64, aarch64, vex_ok) {
            let _ = b.enable(flag);
        }
        if let Ok(derived) = b.finish(isa.flags().clone()) {
            out.insert(key, derived);
        }
    }
    out
}

/// One queued function job: the declaration index (phase (C) re-orders
/// results), the job itself, and the producing CGU's result sink.
/// `Err` carries a `run_job` panic back to its CGU thread — the same
/// propagation `thread::scope` used to give at join.
struct GMsg {
    i: usize,
    j: FnJob,
    done: std::sync::mpsc::Sender<(usize, std::thread::Result<FnJob>)>,
}

/// The process-wide phase-(B) pool: one `VecDeque` of `GMsg` behind a
/// short-lock mutex + condvar, N = `PLIRON_PAR` or
/// `available_parallelism` workers — every CGU used to scope-spawn its
/// own N workers, so `G` concurrent CGUs ran `G×N` threads at once and
/// each CGU's drain idled on its own tail. A shared queue fixes both:
/// compute threads stay ≈ cores and a CGU's tail runs on whichever
/// worker is free, whichever CGU produced it.
///
/// The mutex guards only the queue (pops hold it briefly) — never a
/// blocking `recv` — because draining producers pop jobs too
/// (work-while-you-wait, same shape as `cgupool`'s `run_until`); a
/// `Mutex<mpsc::Receiver>` would deadlock them behind a parked worker.
struct FPool {
    m: std::sync::Mutex<FQueue>,
    cv: std::sync::Condvar,
}

/// A queued job with its scheduling key: largest function first
/// (`insts`), FIFO (`seq`) among equals. Longest-processing-time-first:
/// jobs stream in declaration order from every live CGU, and a parser
/// megafunction queued behind two thousand small ones used to start
/// only once the pool had drained them — its ~0.5 s pipeline then ran
/// alone on one core as the compile's tail. Picking the largest queued
/// job first keeps that work overlapped with the small ones. Phase (C)
/// applies results in declaration order, so the pop order never
/// reaches the output (docs/determinism.md R3). `PLIRON_FNLPT=0`
/// restores plain FIFO.
struct FItem {
    insts: u32,
    seq: u64,
    m: GMsg,
}

impl PartialEq for FItem {
    fn eq(&self, o: &Self) -> bool {
        self.seq == o.seq
    }
}
impl Eq for FItem {}
impl PartialOrd for FItem {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for FItem {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        // Max-heap: bigger first, then the earlier `seq`.
        self.insts
            .cmp(&o.insts)
            .then_with(|| o.seq.cmp(&self.seq))
    }
}

struct FQueue {
    lpt: bool,
    seq: u64,
    heap: std::collections::BinaryHeap<FItem>,
    fifo: std::collections::VecDeque<GMsg>,
}

impl FQueue {
    fn push(&mut self, m: GMsg) {
        if self.lpt {
            let insts = m.j.func.dfg.num_insts().min(u32::MAX as usize) as u32;
            self.seq += 1;
            self.heap.push(FItem { insts, seq: self.seq, m });
        } else {
            self.fifo.push_back(m);
        }
    }

    fn pop(&mut self) -> Option<GMsg> {
        if self.lpt {
            self.heap.pop().map(|it| it.m)
        } else {
            self.fifo.pop_front()
        }
    }
}

/// Default worker count for the shared phase-(B) pool: `available_parallelism()`,
/// capped by `PLIRON_FNPOOL_CAP` when set to a positive integer (`=0` disables
/// the cap). Explicit `PLIRON_PAR=N` overrides this completely. Each worker
/// keeps a persistent `cranelift_codegen::Context` (plus regalloc2 scratch)
/// alive for the whole compile, so capping avoids 14-64 idle high-water
/// contexts on high-core hosts and single-CGU crates.
fn default_par() -> usize {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    match crate::env_get("PLIRON_FNPOOL_CAP").and_then(|v| v.parse::<usize>().ok()) {
        Some(cap) if cap > 0 => n.min(cap),
        _ => n,
    }
}

// r[impl par.pool.lower-threads]
fn fn_pool() -> &'static FPool {
    static POOL: std::sync::OnceLock<&'static FPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = crate::env_get("PLIRON_PAR")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(default_par)
            .max(1);
        let p: &'static FPool = Box::leak(Box::new(FPool {
            m: std::sync::Mutex::new(FQueue {
                lpt: crate::pass_enabled("PLIRON_FNLPT"),
                seq: 0,
                heap: std::collections::BinaryHeap::new(),
                fifo: std::collections::VecDeque::new(),
            }),
            cv: std::sync::Condvar::new(),
        }));
        for _ in 0..n {
            std::thread::spawn(move || fn_worker(p));
        }
        p
    })
}

fn fn_pool_push(p: &FPool, m: GMsg) {
    p.m.lock().unwrap_or_else(|e| e.into_inner()).push(m);
    p.cv.notify_one();
}

fn fn_pool_pop(p: &FPool) -> Option<GMsg> {
    p.m.lock().unwrap_or_else(|e| e.into_inner()).pop()
}

fn fn_worker(p: &'static FPool) {
    pliron_cfg::jearena::bind_thread();
    let mut wcl = cranelift_codegen::Context::new();
    loop {
        let GMsg { i, mut j, done } = {
            let mut q = p.m.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(m) = q.pop() {
                    break m;
                }
                q = p.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let sh = j.sh.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_job(&mut j, &mut wcl, &sh);
            j
        }));
        pliron_cfg::jearena::purge_epoch();
        let _ = done.send((i, r));
    }
}

thread_local! {
    /// `cgupool::run_until`'s step-once closure, installed for the
    /// duration of a CGU thread's wait loop: this thread's phase-(B)
    /// drain calls it when both its result channel and the fn pool are
    /// empty, converting the `drx.recv()` park into another CGU's
    /// iropt/lowering work. TLS because threading a callback through
    /// `finish_b`/`lower_to_object`/`lower_module` would need a new
    /// `dyn Fn` param on the whole path — and a nested `run_job`'s own
    /// drain must reach the same slot anyway.
    static CGU_STEAL: std::cell::RefCell<Option<std::rc::Rc<dyn Fn() -> bool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install/clear the CGU-job stealer for the calling thread.
/// `cgupool::run_until` sets it on entry and clears it on return.
pub fn set_cgu_steal(f: Option<std::rc::Rc<dyn Fn() -> bool>>) {
    CGU_STEAL.with(|c| *c.borrow_mut() = f);
}

/// Run one stolen CGU job if a stealer is installed and a job is
/// runnable. `false` means "no work available" — park as usual.
fn cgu_steal() -> bool {
    crate::pass_enabled("PLIRON_CGUSTEAL")
        && CGU_STEAL.with(|c| c.borrow().as_ref().cloned().is_some_and(|f| f()))
}

thread_local! {
    /// Reusable per-thread `cranelift_codegen::Context` shared between
    /// `steal_fnjob` and `Pending::Pool`'s drain loop, so each CGU thread
    /// retains one high-water `Context` instead of two. Swapped out while in
    /// use so a re-entrant `cgu_steal()` drain never double-borrows (a nested
    /// call uses a temporary `Context` that drops on return).
    static TLS_CLCTX: std::cell::RefCell<Option<cranelift_codegen::Context>> =
        const { std::cell::RefCell::new(None) };
}

fn with_tls_clctx<R>(f: impl FnOnce(&mut cranelift_codegen::Context) -> R) -> R {
    let mut ctx = TLS_CLCTX
        .with(|c| c.borrow_mut().take())
        .unwrap_or_else(cranelift_codegen::Context::new);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut ctx)));
    TLS_CLCTX.with(|c| {
        let mut slot = c.borrow_mut();
        if slot.is_none() {
            *slot = Some(ctx);
        }
    });
    match r {
        Ok(v) => v,
        Err(p) => std::panic::resume_unwind(p),
    }
}

/// Pop and run one queued phase-(B) job on the calling thread — the
/// same work-while-you-wait the drain loop does, exported so threads
/// parked in `cgupool::run_until` lend their core to the shared queue
/// instead of sleeping on its condvar while pipeline work waits.
/// Returns `false` when the queue was empty.
pub fn steal_fnjob() -> bool {
    let Some(GMsg { i, mut j, done }) = fn_pool_pop(fn_pool()) else {
        return false;
    };
    let sh = j.sh.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_tls_clctx(|c| run_job(&mut j, c, &sh));
        j
    }));
    pliron_cfg::jearena::purge_epoch();
    let _ = done.send((i, r));
    true
}

/// Phase (B) of one function: CLIF pipeline, verify, cranelift compile.
/// Self-contained — everything it touches is `j`/`clctx`/`sh`.
/// `PLIRON_MEMFAST_LEAF`: `(k, loops)` when on: the inline copy's chunk
/// and whether sites inside loops are taken (`=2`; `=1` outside loops).
fn copyleaf_mode() -> Option<(i64, bool)> {
    let loops = match crate::env_get("PLIRON_MEMFAST_LEAF") {
        Some("1") => false,
        Some("2") => true,
        _ => return None,
    };
    Some((if crate::pass_enabled("PLIRON_SIMD") { 16 } else { 8 }, loops))
}

/// `PLIRON_MEMFAST_LEAF`: rewrite the checked copy sites of `func` into
/// calls to the CGU's leaf helper `fid`.
fn copyleaf_apply(func: &mut ir::Function, fid: FuncId, sh: &JobShared, n: &str) {
    let Some((k, loops)) = copyleaf_mode() else { return };
    let pt = sh.tcfg.pointer_type();
    let cc = sh.isa.default_call_conv();
    let nl = pliron_clif_opt::copyleaf::run(func, pt, k, loops, &mut |f| {
        let mut sig = Signature::new(cc);
        for _ in 0..3 {
            sig.params.push(AbiParam::new(pt));
        }
        let sr = f.import_signature(sig);
        let nr = f.declare_imported_user_function(ir::UserExternalName::new(0, fid.as_u32()));
        f.import_function(ir::ExtFuncData {
            name: ir::ExternalName::User(nr),
            signature: sr,
            colocated: true,
            patchable: false,
        })
    });
    if nl > 0 && pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::memfast", "copyleaf\t{n}\t{nl}");
    }
    if nl > 0
        && sh.verify_env
        && let Err(e) = cranelift_codegen::verify_function(func, sh.isa.flags())
    {
        panic!("copyleaf broke `{n}`: {e}\n{}", func.display());
    }
}

fn run_job(j: &mut FnJob, clctx: &mut cranelift_codegen::Context, sh: &JobShared) {
    run_job_inner(j, clctx, sh);
    // Per-function scratch tables reused across this function's passes
    // (docs/history/2026-12-23-table-reuse.md) go with the function.
    cranelift_codegen::pliron_release_spares();
    pliron_clif_opt::bufpool::release();
}

fn run_job_inner(j: &mut FnJob, clctx: &mut cranelift_codegen::Context, sh: &JobShared) {
    // `PLIRON_DEBUG_PANIC=<substr>`: panic on any job whose name contains
    // the substring — exercises the pooled-worker panic propagation path
    // (a panic must abort the compile cleanly, never hang).
    static DEBUG_PANIC: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| std::env::var("PLIRON_DEBUG_PANIC").ok());
    if DEBUG_PANIC.as_ref().is_some_and(|s| j.name.contains(s.as_str())) {
        panic!("PLIRON_DEBUG_PANIC injected panic in {}", j.name);
    }
    CUR_FN.with(|c| {
        let mut c = c.borrow_mut();
        c.clear();
        c.push_str(&j.name);
    });
    clctx.func = std::mem::replace(&mut j.func, ir::Function::new());
    if let Some(mut fcc) = j.fcc.take() {
        // `PLIRON_FASTCC` second phase: the pipeline already ran. The
        // callee table is thread state of the vendored Cranelift, set
        // only around this one compile; the guard clears it if the
        // compile panics, so a stale table never meets another CGU's
        // function ids.
        struct End;
        impl Drop for End {
            fn drop(&mut self) {
                let _ = cranelift_codegen::pliron_fastcc_end();
            }
        }
        if let Some(fid) = j.copyleaf {
            copyleaf_apply(&mut clctx.func, fid, sh, &j.name);
        }
        let fcc_extra = pliron_clif_opt::codecache::on()
            .then(|| pliron_clif_opt::codecache::fcc_bytes(&fcc.callees));
        cranelift_codegen::pliron_fastcc_begin(std::mem::take(&mut fcc.callees));
        let end = End;
        compile_job(j, clctx, sh, fcc_extra.as_deref());
        std::mem::forget(end);
        fcc.written = cranelift_codegen::pliron_fastcc_end();
        j.fcc = Some(fcc);
        return;
    }
    let n = j.name.as_str();
    if j.dump {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::dump", "==== clif {n} ====\n{}", clctx.func.display())
        };
    }
    // r[impl clif.verify]
    let mut verify_full = sh.verify_full_env;
    let snapshot = (sh.verify_env && !verify_full).then(|| clctx.func.clone());
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::frozen", "==== {n}: noalias={:?} deref={:?}", j.noalias, j.deref)
        };
    }
    let tron = pliron_cfg::tracing_on();
    let _sfn = tron.then(|| tracing::info_span!(target: "pliron::fn", "fn", name = j.name).entered());
    let cpu_pipe = pliron_cfg::step_cpu_timing_on()
        .then(pliron_cfg::thread_cpu_time)
        .flatten();
    let tpipe = std::time::Instant::now();
    let _spipe = tron.then(|| tracing::info_span!(target: "pliron::pipeline", "pipeline").entered());
    let _pgpipe = sh.prof.activity("pliron_pipeline", Some(n));
    'retry: loop {
        {
            // Per-step self-profile events ride `sess.prof` through
            // this hook — `-Zself-profile` shows each step next to
            // LLVM's `LLVM_passes` activities on the same clock.
            // Scoped to the block so Pipe's borrow set stays per-try.
            let prof_hook =
                |nm: &'static str| -> Box<dyn Send + '_> { sh.prof.activity(nm, None) };
            let mut pipe = crate::pipeline::Pipe {
                const_tables: &sh.const_tables,
                region_nn: &j.region_nn,
                cur_step: "",
                clctx,
                isa: sh.fn_isa(j.target_features),
                fname: n,
                func_id: j.id,
                uen_syms: &j.uen_syms,
                nonnull: &mut j.nonnull,
                vfacts: &mut j.vfacts,
                derived: &mut j.derived,
                frozen: &mut j.frozen,
                noalias: &mut j.noalias,
                scoped_na: &mut j.scoped_na,
                deref: &mut j.deref,
                nowrite: &j.nowrite,
                call_frozen: &j.call_frozen,
                nounwind: &j.nounwind,
                scoped: &j.scoped,
                invariant: &j.invariant,
                operand_frozen: &mut j.operand_frozen,
                fact_bits: &mut j.fact_bits,
                block_region: &j.block_region,
                prof: &j.prof,
                region_parent: &sh.region_parent,
                inst_region: Default::default(),
                lifetimes: &mut j.lifetimes,
                renames: Vec::new(),
                site_facts: Default::default(),
                nocap: &j.nocap,
                wclean: &j.wclean,
                edge_kills: Vec::new(),
                dbg_slots: &j.dbg_slots,
                target: sh.target,
                tcfg: sh.tcfg,
                simd: sh.simd,
                cmp64: sh.cmp64,
                has_eh: sh.has_eh,
                flags: &sh.fn_flags,
                dump: j.dump,
                verify_full,
                since_reap: false,
                slots_merged: false,
                unopt: j.unopt,
                stats: &mut j.stats,
                carry_log: Vec::new(),
                prof_hook: Some(&prof_hook),
                fn_names: &sh.fn_names,
                corpus_syms: j.corpus_syms.as_deref(),
            };
            // Debug bisection: same `PLIRON_PIPEFN[X]` filter as the
            // wasm path — the pipeline runs only on matching fns.
            // r[impl clif.optfns]
            let run_pipe = crate::env_get("PLIRON_PIPEFN").is_none_or(|f| n.contains(&f))
                && crate::env_get("PLIRON_PIPEFNX").is_none_or(|f| !n.contains(&f))
                && pliron_cfg::fn_opt_selected(n);
            if run_pipe {
                pipe.seed_fact_bits();
                crate::pipeline::run_pipeline(&mut pipe);
            }
        }
        if crate::env_get("PLIRON_VCODE").is_some_and(|f| n.contains(f)) {
            clctx.set_disasm(true);
        }
        // wasm: the verifier runs once after the pipeline by default.
        // A native build hands the function to Cranelift, whose
        // lowering and register allocator reject (most) invalid IR; the
        // wasm emitter takes it as it is, so a pass that left a use of
        // a non-dominating value produced a module that read a local
        // its path never wrote (esplit in loro's movable_list_state,
        // found 2026-11-16). No snapshot is kept for this default: the
        // panic says to rerun with `PLIRON_VERIFY=full` for the step.
        // `PLIRON_VERIFY=0` turns it off.
        let verify_end = sh.verify_env || (sh.wasm && *WASM_VERIFY);
        if verify_end
            && let Err(e) = cranelift_codegen::verify_function(&clctx.func, sh.isa.flags())
        {
            if !sh.verify_env {
                panic!(
                    "pipeline broke `{n}` (rerun with PLIRON_VERIFY=full to name the step): {e}"
                );
            }
            if !verify_full && let Some(snap) = &snapshot {
                // Which pass broke it is unknown until the per-pass
                // checks run — restore and re-run them.
                clctx.func = snap.clone();
                verify_full = true;
                continue 'retry;
            }
            panic!("pipeline broke `{n}`: {e}\n{}", clctx.func.display());
        }
        break 'retry;
    }
    // PGO: hand the blocks' profile counts to the backend (placement
    // and spill-weight frequencies read them under `PLIRON_PGO_FREQ=1`).
    // Blocks the CLIF passes created carry none; the estimator falls back
    // to its static rules around them.
    if !j.prof.is_empty() {
        for (&b, &c) in &j.prof {
            if clctx.func.layout.is_block_inserted(b) {
                clctx.func.layout.set_prof_count(b, c);
            }
        }
        prof_infer(&mut clctx.func);
    }
    drop(_spipe);
    // `*pipeline*`/`*compile*` pseudo-steps in `timing` split the
    // per-function total for the tier-1 cache sizing question.
    let dpipe = cpu_pipe
        .and_then(|c0| pliron_cfg::thread_cpu_time().map(|c1| c1.saturating_sub(c0)))
        .unwrap_or_else(|| tpipe.elapsed());
    *j.stats.timing.entry("*pipeline*").or_default() += dpipe;
    pliron_cfg::trace("*pipeline*", dpipe.as_secs_f64() * 1e3, n);
    if j.dump {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::dump", "==== clif {n} final ====\n{}", clctx.func.display())
        };
    }
    // `PLIRON_LIBCALL_DIRECT` (default on via DEFAULT_ON; `=0` off):
    // memcpy/memmove/memset/memcmp
    // libcalls are direct `bl`/`call` (the linker adds a stub/PLT entry, as
    // clang's output does) instead of `adrp; ldr [GOT]; blr` / `call *got`.
    if !sh.wasm && pliron_cfg::env_is("PLIRON_LIBCALL_DIRECT", "1") {
        for (_, ef) in clctx.func.dfg.ext_funcs.iter_mut() {
            if matches!(ef.name, ir::ExternalName::LibCall(_)) {
                ef.colocated = true;
            }
        }
    }
    // `PLIRON_MEMFAST_LEAF` (opt-in): count the copy sites whose size tiers
    // survived the pipeline and check (`pliron_clif_opt::copyleaf`); the
    // CGU defines its leaf helper when there are enough, and the FASTCC
    // phase rewrites them (`copyleaf_apply`).
    if sh.fastcc && !sh.wasm && let Some((k, loops)) = copyleaf_mode() {
        j.copyleaf_n = pliron_clif_opt::copyleaf::count(&mut clctx.func, sh.tcfg.pointer_type(), k, loops) as u32;
    }
    // `PLIRON_IVSR=2` (opt-in): apply `ivsr` to a copy of the optimized
    // function and keep the copy when it compiles to less frequency-weighted
    // code without more code that runs once per call (`ivsr::pick`). `ivsr` pays where register pressure spilled the base or the
    // stride (brotli's per-position loop) and costs a register elsewhere
    // (short loops, where aarch64's `madd` already did the work); only the
    // allocation tells which. The two scratch compiles happen only where
    // `ivsr` changes something; they publish no FASTCC set.
    // Measured on aarch64 only, where the cost (bytes / 4) is exact.
    if sh.target.is_aarch64() && pliron_cfg::env_is("PLIRON_IVSR", "2") {
        ivsr_pick(&mut clctx.func, sh, n);
    }
    if sh.wasm {
        j.func = std::mem::replace(&mut clctx.func, ir::Function::new());
        clctx.clear();
        if sh.shed {
            j.shed_facts();
        }
        return;
    }
    if sh.fastcc {
        // `PLIRON_FASTCC`: park the optimized CLIF; `fastcc_compile`
        // compiles it once its callees' clobber sets are known. Only the
        // CLIF waits: the lowering facts were the pipeline's inputs.
        j.func = std::mem::replace(&mut clctx.func, ir::Function::new());
        clctx.clear();
        if sh.shed {
            j.shed_facts();
        }
        return;
    }
    compile_job(j, clctx, sh, None);
}

/// `PLIRON_IVSR=2`: replace `func` by its `ivsr` rewrite when that compiles
/// to less frequency-weighted code (see the call site).
fn ivsr_pick(func: &mut ir::Function, sh: &JobShared, n: &str) {
    // `PLIRON_IVSR_MARGIN=<percent>`: the rewrite must win by that much.
    let margin = pliron_cfg::env_get("PLIRON_IVSR_MARGIN").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    if let Some((k, a, b, take)) = pliron_clif_opt::ivsr::pick(func, &*sh.isa, margin)
        && pliron_cfg::tracing_on()
    {
        tracing::debug!(target: "pliron::ivsr", "pick {n}: rewrites {k} cost {a:?} -> {b:?} take {take}");
    }
}

/// The Cranelift half of [`run_job`]: compile `clctx.func` (the job's
/// optimized CLIF) and store the code in `j`.
///
/// `fcc_extra`: the FASTCC callee table installed for this compile,
/// serialized for the compile cache's key (`None` outside FASTCC or with
/// the cache off).
fn compile_job(
    j: &mut FnJob,
    clctx: &mut cranelift_codegen::Context,
    sh: &JobShared,
    fcc_extra: Option<&[u8]>,
) {
    let n = j.name.as_str();
    let tron = pliron_cfg::tracing_on();
    // Panics inside Cranelift (verifier, egraph, regalloc asserts)
    // bypass the Err path below — catch and rethrow so the message
    // carries the function name and final CLIF for reproduction.
    // Narrow vectors (i8x8 from core_simd masks): ISLE lowers only
    // 128-bit ops. When emit names an unsupported vector type,
    // scalarize every inst touching it and retry.
    let cpu_comp = pliron_cfg::step_cpu_timing_on()
        .then(pliron_cfg::thread_cpu_time)
        .flatten();
    let tcomp = std::time::Instant::now();
    let _scomp = tron.then(|| tracing::info_span!(target: "pliron::pipeline", "compile").entered());
    let _pgcomp = sh.prof.activity("pliron_compile", Some(n));
    if clctx.func.dfg.values_labels.is_some() {
        dbg_phi_labels(&mut clctx.func);
    }
    if sh.dbg {
        dbg_const_srclocs(&mut clctx.func);
    }
    // `PLIRON_RA_EXPLAIN=<symbol substring>`: log regalloc2's split and
    // evict decisions for matching functions (stderr, `ra2x:` lines).
    let explain = crate::env_get("PLIRON_RA_EXPLAIN").is_some_and(|p| n.contains(p));
    if crate::env_get("PLIRON_RA2_STATS").is_some()
        || crate::env_get("PLIRON_PREVCODE").is_some()
        || crate::env_get("PLIRON_FLAGDUP_FN").is_some()
        || crate::env_get("PLIRON_FLAGDUP_TRACE").is_some()
        || crate::env_get("PLIRON_FLAGX_TRACE").is_some()
        || crate::env_get("PLIRON_EH_TRACE").is_some()
        || crate::env_get("PLIRON_EH_FN").is_some()
        || crate::env_get("PLIRON_EH_LOCAL").is_some()
        || crate::env_get("PLIRON_PLACE_DEBUG").is_some()
        || crate::env_get("PLIRON_EGSAFE_DEBUG").is_some()
    {
        cranelift_codegen::pliron_set_fn_name(n);
    }
    if explain {
        eprintln!("ra2x: ==== {n} ====");
        cranelift_codegen::ra_set_explain(true);
    }
    let fn_isa = sh.fn_isa(j.target_features);
    // PLIRON: regalloc-inserted vector moves use one width per function.
    // Pick it from the optimized CLIF itself rather than the process-wide
    // target-feature ceiling: an AVX2 runtime-dispatch callee may carry
    // 256-bit values while its SSE2 callers in the same crate must keep
    // xmm-sized moves/spills. The override is thread-local because CGU
    // compilation is parallel.
    let vec_move_bits = if sh.x64 {
        let widest = clctx
            .func
            .dfg
            .values()
            .map(|v| clctx.func.dfg.value_type(v))
            .filter(|t| t.is_vector())
            .map(|t| t.bits())
            .max()
            .unwrap_or(0);
        match widest {
            0..=128 => 128,
            129..=256 => 256,
            _ => 512,
        }
    } else {
        128
    };
    let wide_vec_ret = clctx
        .func
        .signature
        .returns
        .iter()
        .any(|p| p.value_type.is_vector() && p.value_type.bits() > 128);
    struct VecWidthGuard(Option<u32>, bool);
    impl Drop for VecWidthGuard {
        fn drop(&mut self) {
            cranelift_codegen::pliron_set_thread_vector_width(self.0);
            cranelift_codegen::pliron_set_thread_vector_ret(self.1);
        }
    }
    // `PLIRON_CODECACHE` (opt-in): replay a stored compile of exactly
    // this function, ISA, environment and thread state
    // (`pliron_clif_opt::codecache`, whose comment says what the key
    // covers). The key is taken here, after the last change to
    // `clctx.func` before the compile.
    let tcc = std::time::Instant::now();
    let cc_key = (pliron_clif_opt::codecache::on()
        && pliron_clif_opt::codecache::worth(&clctx.func))
    .then(|| {
        let mut extra: Vec<u8> = Vec::with_capacity(64);
        extra.extend_from_slice(env!("PLIRON_LOWER_BUILD_ID").as_bytes());
        extra.extend_from_slice(&(vec_move_bits as u32).to_le_bytes());
        extra.extend_from_slice(&j.target_features.to_le_bytes());
        extra.extend_from_slice(&[
            sh.x64 as u8,
            wide_vec_ret as u8,
            clctx.want_disasm as u8,
            sh.dbg as u8,
            cranelift_codegen::pliron_div64_keep() as u8,
            cranelift_codegen::pliron_div32_keep() as u8,
            cranelift_codegen::pliron_fastcc_active() as u8,
        ]);
        if let Some(t) = fcc_extra {
            extra.extend_from_slice(&(t.len() as u64).to_le_bytes());
            extra.extend_from_slice(t);
        }
        (
            pliron_clif_opt::codecache::key(&clctx.func, fn_isa, &extra),
            pliron_clif_opt::codecache::params_hash(&clctx.func),
        )
    });
    CC_CHECK.with(|c| *c.borrow_mut() = None);
    let cc_hit = cc_key.as_ref().and_then(|(k, _)| pliron_clif_opt::codecache::get(k));
    if cc_key.is_some() {
        pliron_cfg::trace(
            if cc_hit.is_some() { "codecache-hit" } else { "codecache-miss" },
            tcc.elapsed().as_secs_f64() * 1e3,
            n,
        );
    }
    if let Some(e) = cc_hit {
        if !pliron_clif_opt::codecache::check() {
            if explain {
                cranelift_codegen::ra_set_explain(false);
            }
            drop(_scomp);
            let dcomp = tcomp.elapsed();
            *j.stats.timing.entry("*compile*").or_default() += dcomp;
            pliron_cfg::trace("*compile*", dcomp.as_secs_f64() * 1e3, n);
            if cranelift_codegen::pliron_fastcc_active() {
                cranelift_codegen::pliron_fastcc_replay(e.written);
            }
            if sh.dbg {
                j.dbg_vars = e.dbg_vars;
            }
            j.code = Some(e.code);
            if sh.shed {
                j.shed(std::mem::replace(&mut clctx.func.params, ir::function::FunctionParameters::new()));
            } else {
                j.func = std::mem::replace(&mut clctx.func, ir::Function::new());
            }
            clctx.clear();
            return;
        }
        CC_CHECK.with(|c| *c.borrow_mut() = Some(e));
    }
    // r[impl clif.lower.vecretry]
    let mut vec_retry = 0;
    let defr = loop {
        let defr = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let old = cranelift_codegen::pliron_set_thread_vector_width(
                sh.x64.then_some(vec_move_bits),
            );
            let old_ret = cranelift_codegen::pliron_set_thread_vector_ret(wide_vec_ret);
            let _guard = VecWidthGuard(old, old_ret);
            clctx
                .compile(fn_isa, &mut ControlPlane::default())
                .map(|_| ())
                .map_err(|e| e.inner)
        }));
        let msg = match &defr {
            Ok(Err(e)) => format!("{e}"),
            Ok(_) => {
                // `PLIRON_LAYOUT_STATS`: name the function whose `layout:`
                // line the emitter just printed (pair them up under
                // `PLIRON_PAR=0`).
                if crate::env_set("PLIRON_LAYOUT_STATS") {
                    eprintln!("layoutfn: {n}");
                }
                // `PLIRON_REMARKS`: the frame's regions, so a tool can tell
                // regalloc spill traffic from explicit-slot traffic by
                // `[sp, #off]` (bench/heldout/asmvs.py).
                if pliron_cfg::remarks_on()
                    && let Some([e, j, br, bl, fl, bj, bb]) = cranelift_codegen::pliron_last_layout()
                {
                    pliron_cfg::remark!("layout", n, "order"; "entries={e:.0} jumps={j:.0} branches={br:.0} blocks={bl:.0} floor={fl:.0} backjumps={bj:.0} backbranches={bb:.0}");
                }
                if pliron_cfg::remarks_on() {
                    let [slots, spills, clobber, out, fixed] = cranelift_codegen::pliron_last_frame();
                    pliron_cfg::remark!("frame", n, "layout"; "slots={slots} spills={spills} clobber={clobber} outgoing={out} fixed={fixed}");
                }
                // `PLIRON_FRAME_INFO=<symbol substring>`: where the frame
                // goes (stack slots, spills, callee saves, outgoing args).
                if let Some(f) = crate::env_get("PLIRON_FRAME_INFO")
                    && n.contains(f)
                {
                    let [slots, spills, clobber, out, fixed] = cranelift_codegen::pliron_last_frame();
                    eprintln!("frame-info {n}: slots={slots} spills={spills} clobber={clobber} outgoing={out} fixed={fixed}");
                }
                break defr;
            }
            Err(p) => p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        };
        // Look for a fixed vector type in the message
        // ("`v3 = iadd.i8x8 v0, v1`", "value of type i8x8").
        let vt = {
            use ir::types::*;
            let re: [(&str, ir::Type); 7] = [
                ("i8x8", I8X8),
                ("i16x4", I16X4),
                ("i32x2", I32X2),
                ("f32x2", F32X2),
                ("i8x4", I8X4),
                ("i16x2", I16X2),
                ("i8x2", I8X2),
            ];
            re.iter()
                .find(|(t, _)| msg.contains(&format!(".{t}")) || msg.contains(&format!(" {t}")))
                .map(|(_, ty)| *ty)
        };
        if let Some(t) = vt.filter(|t| t.is_vector() && t.bits() < 128 && sh.x64) {
            if vec_retry >= 4 || crate::veclegalize::run(&mut clctx.func, t, &sh.target) == 0 {
                break defr;
            }
            vec_retry += 1;
            // Seeded cfg/domtree describe the pre-legalize func.
            clctx.cfg.clear();
            clctx.domtree.clear();
            continue;
        }
        break defr;
    };
    if explain {
        cranelift_codegen::ra_set_explain(false);
    }
    drop(_scomp);
    let dcomp = cpu_comp
        .and_then(|c0| pliron_cfg::thread_cpu_time().map(|c1| c1.saturating_sub(c0)))
        .unwrap_or_else(|| tcomp.elapsed());
    *j.stats.timing.entry("*compile*").or_default() += dcomp;
    pliron_cfg::trace("*compile*", dcomp.as_secs_f64() * 1e3, n);
    // Cranelift's own pass profiler: `emit:<pass>` pseudo-steps show
    // where inside `compile` (vcode lower/emit, regalloc) time goes.
    if pliron_cfg::env_set("PLIRON_TIMING")
        || (pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::timing", tracing::Level::INFO))
        || pliron_cfg::env_get("PLIRON_TRACE_FILE").is_some()
    {
        for (d, t) in cranelift_codegen::timing::take_current().self_times() {
            *j.stats
                .timing
                .entry(format!("emit:{d}").leak())
                .or_default() += t;
            pliron_cfg::trace(&format!("emit:{d}"), t.as_secs_f64() * 1e3, n);
        }
    } else {
        let _ = cranelift_codegen::timing::take_current();
    }
    match defr {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => j.err = Some(e),
        Err(e) => {
            eprintln!("cranelift panicked in `{n}`\n{}", clctx.func.display());
            // The worker reuses `clctx` for the next job: a panic here
            // would otherwise leave cfg/domtree/loop_analysis seeded
            // with this function's analyses, and the next compile's
            // `optimize` would run against stale block indices.
            clctx.clear();
            std::panic::resume_unwind(e);
        }
    }
    j.code = clctx.take_compiled_code();
    if sh.shed && sh.dbg
        && let Some(code) = &j.code
    {
        j.dbg_vars = Some(dbg_slot_vars(&clctx.func, code));
    }
    if let Some((k, ph)) = &cc_key
        && let Some(code) = &j.code
    {
        cc_store(j, clctx, sh, k, ph, code);
    }
    if sh.shed && j.code.is_some() {
        j.shed(std::mem::replace(&mut clctx.func.params, ir::function::FunctionParameters::new()));
    } else {
        j.func = std::mem::replace(&mut clctx.func, ir::Function::new());
    }
    // `optimize` leaves cfg/domtree/loop_analysis valid for this
    // func — drop them like `clear_context` did so the next job's
    // compile doesn't verify against a stale cfg.
    clctx.clear();
}

thread_local! {
    /// `PLIRON_CODECACHE_CHECK`: the entry a hit found, compared with the
    /// fresh compile in `cc_store`.
    static CC_CHECK: std::cell::RefCell<Option<pliron_clif_opt::codecache::Entry>> =
        const { std::cell::RefCell::new(None) };
}

/// `PLIRON_CODECACHE`: store what this compile produced under `k`. Refused
/// when the compile changed the function's external-name table (`ph` is
/// its hash before): a hit keeps the pre-compile table, and emission
/// resolves relocations through it. Under `PLIRON_CODECACHE_CHECK` an
/// entry found at lookup is compared instead.
fn cc_store(
    j: &FnJob,
    clctx: &cranelift_codegen::Context,
    sh: &JobShared,
    k: &[u8; 32],
    ph: &[u8; 32],
    code: &cranelift_codegen::CompiledCode,
) {
    use pliron_clif_opt::codecache as cc;
    let t0 = std::time::Instant::now();
    let found = CC_CHECK.with(|c| c.borrow_mut().take());
    if cc::params_hash(&clctx.func) != *ph {
        cc::REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(found.is_none(), "codecache check: `{}` hit an entry its compile cannot store", j.name);
        return;
    }
    let e = cc::Entry {
        code: code.clone(),
        written: cranelift_codegen::pliron_fastcc_active()
            .then(cranelift_codegen::pliron_fastcc_written_peek)
            .flatten(),
        dbg_vars: sh.dbg.then(|| j.dbg_vars.clone().unwrap_or_else(|| dbg_slot_vars(&clctx.func, code))),
    };
    let t1 = std::time::Instant::now();
    match found {
        Some(f) => assert!(f == e, "codecache check: stored compile of `{}` differs from a fresh one", j.name),
        None => cc::put(k, &e),
    }
    pliron_cfg::trace("codecache-entry", (t1 - t0).as_secs_f64() * 1e3, &j.name);
    pliron_cfg::trace("codecache-put", t1.elapsed().as_secs_f64() * 1e3, &j.name);
}

/// `PLIRON_FASTCC=1`: a private calling convention for local functions,
/// as per-callee clobber sets (interprocedural register allocation).
///
/// Rust's ABI is unspecified, so a direct call that can only reach one
/// body compiled in this object need not assume the platform's whole
/// caller-saved set destroyed — only what that body (and everything it
/// calls) really writes before it returns. Phase (B) ran only the CLIF
/// pipeline (`JobShared::fastcc`); this is the second phase:
///
/// 1. Build the direct call graph of the CGU from the final CLIF
///    (`call`/`try_call` to a function with a job here).
/// 2. Find its strongly connected components (Tarjan; roots and
///    successors in declaration order).
/// 3. Compile callees first: a component starts when every component it
///    calls is done, and whatever is ready runs in parallel on the fn
///    pool (`FnJob::fcc`, `run_job`). After each compile take the set
///    of registers the machine code may write
///    (`cranelift_codegen::pliron_fastcc_end`, computed from the regalloc
///    result in `VCode::pliron_written_regs`) and *record* it if the
///    function is in `ok` (a local or hidden strong definition, not
///    variadic) and not part of a cycle (recursion gets no reduced set).
/// 4. Each compile has the recorded sets of the function's direct callees
///    installed (`pliron_fastcc_begin`); the aarch64 call lowering
///    *consumes* them, intersecting a plain direct `call`'s ABI clobber
///    set with the callee's set (never for `try_call`).
///
/// Soundness: the caller's assumption only shrinks to a superset of what
/// the bound body destroys on a path that returns. A callee without a
/// recorded set (other CGU, import, cycle member, tail-calling body)
/// keeps the full ABI set, and a recorded set already contains the
/// clobbers of every call its body makes, so the property is transitive.
/// What a function is given depends only on the call graph, so the
/// output does not depend on scheduling.
///
/// `PLIRON_TRACE=pliron::fastcc` prints one `fastcc-sites` line per CGU
/// (what happened to every direct call site), `=debug` one `fastcc-site`
/// line per site.
fn fastcc_compile(
    jobs: Vec<FnJob>,
    ok: &FxHashSet<u32>,
    seed: &[(u32, cranelift_codegen::PlironRegSet)],
    name: &str,
    nthreads: usize,
) -> Vec<FnJob> {
    let t0 = std::time::Instant::now();
    let n = jobs.len();
    let idx: FxHashMap<u32, usize> =
        jobs.iter().enumerate().map(|(i, j)| (j.id.as_u32(), i)).collect();
    // Direct callees with a job in this CGU, per job, sorted and deduped.
    let succ: Vec<Vec<usize>> = jobs
        .iter()
        .map(|j| {
            let f = &j.func;
            let mut out: Vec<usize> = Vec::new();
            for b in f.layout.blocks() {
                for inst in f.layout.block_insts(b) {
                    let fr = match f.dfg.insts[inst] {
                        ir::InstructionData::Call { func_ref, .. }
                        | ir::InstructionData::TryCall { func_ref, .. } => func_ref,
                        _ => continue,
                    };
                    let ir::ExternalName::User(nr) = f.dfg.ext_funcs[fr].name else {
                        continue;
                    };
                    let Some(un) = f.params.user_named_funcs().get(nr) else {
                        continue;
                    };
                    if un.namespace == 0
                        && let Some(&c) = idx.get(&un.index)
                    {
                        out.push(c);
                    }
                }
            }
            out.sort_unstable();
            out.dedup();
            out
        })
        .collect();
    // Iterative Tarjan: SCCs come out callee-first.
    const UNSEEN: usize = usize::MAX;
    let mut num = vec![UNSEEN; n];
    let mut low = vec![0usize; n];
    let mut on = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut sccs: Vec<Vec<usize>> = Vec::new();
    let mut next = 0usize;
    for root in 0..n {
        if num[root] != UNSEEN {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        num[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&mut (v, ref mut k)) = work.last_mut() {
            if let Some(&w) = succ[v].get(*k) {
                *k += 1;
                if num[w] == UNSEEN {
                    num[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    work.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(num[w]);
                }
            } else {
                work.pop();
                if let Some(&(p, _)) = work.last() {
                    low[p] = low[p].min(low[v]);
                }
                if low[v] == num[v] {
                    let mut scc = Vec::new();
                    loop {
                        let w = stack.pop().unwrap();
                        on[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    scc.sort_unstable();
                    sccs.push(scc);
                }
            }
        }
    }
    let mut sets: FxHashMap<u32, cranelift_codegen::PlironRegSet> = FxHashMap::default();
    // `PLIRON_TRACE=pliron::fastcc`: what happened to every direct call
    // site of the CGU (one line per CGU, summed by a script).
    let stats_on = pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::fastcc", tracing::Level::INFO);
    // [plain calls, callee outside the CGU, callee not eligible (linkage,
    //  variadic), eligible without a set (cycle, tail call), set == whole
    //  ABI set, narrowed, caller-saved registers left alone at narrowed
    //  sites, try_calls to a callee with a useful set]
    let mut site = [0u64; 8];
    // Caller-saved registers of the AAPCS64 a set leaves alone: x0-x15
    // and v0-v31 (x16/x17 are always added back at the call).
    let free = |s: &cranelift_codegen::PlironRegSet| -> u64 {
        (0..16).filter(|&e| !s.contains_enc(e, false)).count() as u64
            + (0..32).filter(|&e| !s.contains_enc(e, true)).count() as u64
    };
    // A component is ready once every component it calls is compiled, so
    // every set a function can consume is recorded before it starts.
    // Ready functions go to the fn pool as their callees' results come
    // back (members of one cycle together: they get no set from each
    // other); what a function is given depends only on the call graph,
    // not on the order results arrive in.
    let mut scc_of = vec![0usize; n];
    for (k, scc) in sccs.iter().enumerate() {
        for &i in scc {
            scc_of[i] = k;
        }
    }
    let mut cyclic = vec![false; n];
    // Components this one waits for, and the components waiting for it.
    let mut need = vec![0usize; sccs.len()];
    let mut waiters: Vec<Vec<usize>> = vec![Vec::new(); sccs.len()];
    let mut left: Vec<usize> = sccs.iter().map(|s| s.len()).collect();
    for (k, scc) in sccs.iter().enumerate() {
        let cyc = scc.len() > 1 || succ[scc[0]].contains(&scc[0]);
        let mut deps: Vec<usize> = Vec::new();
        for &i in scc {
            cyclic[i] = cyc;
            deps.extend(succ[i].iter().map(|&c| scc_of[c]).filter(|&d| d != k));
        }
        deps.sort_unstable();
        deps.dedup();
        need[k] = deps.len();
        for d in deps {
            waiters[d].push(k);
        }
    }
    let ids: Vec<u32> = jobs.iter().map(|j| j.id.as_u32()).collect();
    let mut slots: Vec<Option<FnJob>> = jobs.into_iter().map(Some).collect();
    let mut wcl = cranelift_codegen::Context::new();
    let serial = nthreads <= 1;
    let (dtx, drx) = std::sync::mpsc::channel::<(usize, std::thread::Result<FnJob>)>();
    let pool = (!serial).then(fn_pool);
    // Components whose callees are all compiled, not yet started.
    let mut ready: Vec<usize> = (0..sccs.len()).filter(|&k| need[k] == 0).collect();
    ready.reverse();
    let mut done = 0usize;
    let mut out = 0usize;
    while done < n {
        // Start everything that is ready.
        while let Some(k) = ready.pop() {
            for &i in &sccs[k] {
            if stats_on {
                let f = &slots[i].as_ref().unwrap().func;
                let sites_on = tracing::enabled!(target: "pliron::fastcc", tracing::Level::DEBUG);
                for b in f.layout.blocks() {
                    for inst in f.layout.block_insts(b) {
                        let (fr, tc) = match f.dfg.insts[inst] {
                            ir::InstructionData::Call { func_ref, .. } => (func_ref, false),
                            ir::InstructionData::TryCall { func_ref, .. } => (func_ref, true),
                            ir::InstructionData::CallIndirect { .. }
                            | ir::InstructionData::TryCallIndirect { .. } => {
                                if sites_on {
                                    tracing::debug!(target: "pliron::fastcc", "fastcc-site\t{}\t*\tindirect", slots[i].as_ref().unwrap().name);
                                }
                                continue;
                            }
                            _ => continue,
                        };
                        let un = match f.dfg.ext_funcs[fr].name {
                            ir::ExternalName::User(nr) => {
                                f.params.user_named_funcs().get(nr).filter(|un| un.namespace == 0)
                            }
                            _ => None,
                        };
                        let callee = un.and_then(|un| idx.get(&un.index).map(|_| un.index));
                        let set = callee.and_then(|id| sets.get(&id));
                        let class = match (tc, callee, set) {
                            (true, _, Some(s)) if free(s) > 0 => {
                                site[7] += 1;
                                "trycall"
                            }
                            (true, ..) => "trycall-other",
                            (false, None, _) => {
                                site[1] += 1;
                                "extern"
                            }
                            (false, Some(id), None) if !ok.contains(&id) => {
                                site[2] += 1;
                                "ineligible"
                            }
                            (false, Some(_), None) => {
                                site[3] += 1;
                                "noset"
                            }
                            (false, Some(_), Some(s)) => {
                                let n = free(s);
                                if n == 0 {
                                    site[4] += 1;
                                    "full"
                                } else {
                                    site[5] += 1;
                                    site[6] += n;
                                    "narrowed"
                                }
                            }
                        };
                        if !tc {
                            site[0] += 1;
                        }
                        if sites_on {
                            let cn = un
                                .and_then(|un| slots[i].as_ref().unwrap().sh.fn_names.get(un.index as usize))
                                .map_or("?", |s| s.as_str());
                            tracing::debug!(target: "pliron::fastcc", "fastcc-site\t{}\t{cn}\t{class}", slots[i].as_ref().unwrap().name);
                        }
                    }
                }
            }
                let callees: Vec<((u32, u32), cranelift_codegen::PlironRegSet)> = succ[i]
                    .iter()
                    .filter_map(|&c| sets.get(&ids[c]).map(|&s| ((0, ids[c]), s)))
                    .chain(seed.iter().map(|&(id, s)| ((0, id), s)))
                    .collect();
                let mut j = slots[i].take().unwrap();
                j.fcc = Some(FccJob { callees, written: None });
                match pool {
                    Some(pool) => fn_pool_push(pool, GMsg { i, j, done: dtx.clone() }),
                    None => {
                        let sh = j.sh.clone();
                        run_job(&mut j, &mut wcl, &sh);
                        let _ = dtx.send((i, Ok(j)));
                    }
                }
                out += 1;
            }
        }
        assert!(out > done, "fastcc: call graph components left with nothing running");
        // One result — or, while none is waiting, one queued job of any
        // CGU (the same work-while-you-wait as `finish_jobs`).
        let r = match drx.try_recv() {
            Ok(r) => Some(r),
            Err(_) => match pool.and_then(fn_pool_pop) {
                Some(GMsg { i, mut j, done: d }) => {
                    let sh = j.sh.clone();
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_job(&mut j, &mut wcl, &sh);
                        j
                    }));
                    let _ = d.send((i, r));
                    None
                }
                None => {
                    if cgu_steal() {
                        None
                    } else {
                        Some(drx.recv().unwrap_or_else(|e| panic!("fn pool disconnected: {e}")))
                    }
                }
            },
        };
        let (i, mut j) = match r {
            Some((i, Ok(j))) => (i, j),
            Some((_, Err(p))) => std::panic::resume_unwind(p),
            None => continue,
        };
        let written = j.fcc.take().and_then(|f| f.written);
        if let Some(w) = written
            && !cyclic[i]
            && j.code.is_some()
            && ok.contains(&ids[i])
        {
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::fastcc", tracing::Level::DEBUG)
            {
                // Bit n: x<n> / v<n> (`harness/fastcc_check.py`).
                let mask = |float: bool| (0..32).fold(0u32, |m, e| m | (u32::from(w.contains_enc(e, float)) << e));
                tracing::debug!(target: "pliron::fastcc", "fastcc-set\t{}\t{:x}\t{:x}", j.name, mask(false), mask(true));
            }
            sets.insert(ids[i], w);
        }
        slots[i] = Some(j);
        done += 1;
        let k = scc_of[i];
        left[k] -= 1;
        if left[k] == 0 {
            // Smallest index first, whatever order the results came in.
            let mut woke: Vec<usize> = Vec::new();
            for &w in &waiters[k] {
                need[w] -= 1;
                if need[w] == 0 {
                    woke.push(w);
                }
            }
            woke.sort_unstable_by(|a, b| b.cmp(a));
            ready.extend(woke);
        }
    }
    drop(dtx);
    let jobs: Vec<FnJob> = slots.into_iter().map(|j| j.unwrap()).collect();
    if pliron_cfg::tracing_on() {
        let useful = sets.values().filter(|s| free(s) > 0).count();
        tracing::info!(target: "pliron::fastcc", "{name}: {} of {n} fns have a clobber set, {} sccs", sets.len(), sccs.len());
        tracing::info!(
            target: "pliron::fastcc",
            "fastcc-sites {name}: fns={n} eligible={} sets={} useful={useful} calls={} extern={} ineligible={} noset={} full={} narrowed={} freed={} trycall={}",
            jobs.iter().filter(|j| ok.contains(&j.id.as_u32())).count(),
            sets.len(),
            site[0], site[1], site[2], site[3], site[4], site[5], site[6], site[7]
        );
    }
    pliron_cfg::trace("*fastcc*", t0.elapsed().as_secs_f64() * 1e3, name);
    jobs
}

/// Phase (B) over the jobs `produce` lowers (each emitted with its
/// declaration index): serial when `nthreads <= 1`, else streamed into the
/// process-wide pool with work-while-you-wait. [`start_jobs`] ends phase
/// (A) and [`finish_jobs`] drains, returning the finished jobs in
/// declaration order; the caller frees what phase (B) no longer reads in
/// between (`PLIRON_LOWERFREE`).
enum Pending {
    Serial(Vec<FnJob>),
    Pool {
        drx: std::sync::mpsc::Receiver<(usize, std::thread::Result<FnJob>)>,
        /// Emitted declaration indices, in `produce` (sorted) order.
        sent: Vec<usize>,
    },
}

/// Phase (A): run `produce`, queueing each job (pool) or collecting it in
/// declaration order (serial).
fn start_jobs(nthreads: usize, produce: &mut dyn FnMut(&mut dyn FnMut(usize, FnJob))) -> Pending {
    if nthreads <= 1 {
        let mut ij: Vec<(usize, FnJob)> = Vec::new();
        produce(&mut |i, j| ij.push((i, j)));
        // Deferred copies produce after the rest: restore declaration order.
        ij.sort_by_key(|&(i, _)| i);
        Pending::Serial(ij.into_iter().map(|(_, j)| j).collect())
    } else {
        // Jobs stream into the process-wide pool as `produce` lowers —
        // phase (B) work from *all* live CGUs shares one worker set, so
        // this CGU's drain tail overlaps the next CGU's serial produce
        // (and vice versa). Results come back indexed so phase (C) sees
        // declaration order; a worker panic travels back as `Err` and is
        // resumed in `finish_jobs`.
        pliron_cfg::jearena::bind_thread();
        let (dtx, drx) =
            std::sync::mpsc::channel::<(usize, std::thread::Result<FnJob>)>();
        let pool = fn_pool();
        let mut sent = Vec::new();
        produce(&mut |i, j| {
            sent.push(i);
            fn_pool_push(
                pool,
                GMsg {
                    i,
                    j,
                    done: dtx.clone(),
                },
            );
        });
        drop(dtx);
        Pending::Pool { drx, sent }
    }
}

/// Phase (B)'s rest: run (serial) or collect (pool) every job; returns them
/// in declaration order. `consume`, when given, runs on each finished job
/// in declaration order *as the results drain* — a caller that moves the
/// function out of `j.func` keeps at most the out-of-order backlog of
/// finished jobs resident instead of every function's optimized CLIF
/// (the wasm emitter translates to a waffle body this way;
/// `PLIRON_WASM_STREAM=0` restores collect-then-consume).
// r[impl clif.lower.phases]
fn finish_jobs(
    p: Pending,
    name: &str,
    mut consume: Option<&mut dyn FnMut(&str, ir::Function)>,
) -> Vec<FnJob> {
    let tpb = std::time::Instant::now();
    // Consume every finished-but-unordered prefix of `sent` from `done`
    // into `out`, in declaration order.
    let mut drain = |done: &mut std::collections::BTreeMap<usize, FnJob>,
                     sent: &[usize],
                     next: &mut usize,
                     out: &mut Vec<FnJob>| {
        while *next < sent.len() {
            match done.remove(&sent[*next]) {
                Some(mut j) => {
                    if let Some(f) = consume.as_deref_mut() {
                        let cf = std::mem::replace(&mut j.func, ir::Function::new());
                        f(&j.name, cf);
                    }
                    out.push(j);
                    *next += 1;
                }
                None => break,
            }
        }
    };
    let jobs = match p {
        Pending::Serial(mut jobs) => {
            let mut wcl = cranelift_codegen::Context::new();
            for j in &mut jobs {
                let sh = j.sh.clone();
                run_job(j, &mut wcl, &sh);
                if let Some(f) = consume.as_deref_mut() {
                    let cf = std::mem::replace(&mut j.func, ir::Function::new());
                    f(&j.name, cf);
                }
            }
            jobs
        }
        Pending::Pool { drx, sent } => {
            let pool = fn_pool();
            // `next` is the declaration-order position whose result the
            // drain loop consumes first; `done` only ever holds results
            // that arrived ahead of `next`, so a `consume` here keeps the
            // resident set to that jitter backlog instead of every CLIF.
            let mut done: std::collections::BTreeMap<usize, FnJob> =
                std::collections::BTreeMap::new();
            let mut out: Vec<FnJob> = Vec::with_capacity(sent.len());
            let mut next = 0usize;
            let mut got = 0usize;
            while got < sent.len() {
                // Take a finished result if one's waiting…
                match drx.try_recv() {
                    Ok((i, Ok(j))) => {
                        done.insert(i, j);
                        got += 1;
                        drain(&mut done, &sent, &mut next, &mut out);
                        continue;
                    }
                    Ok((_, Err(p))) => std::panic::resume_unwind(p),
                    Err(_) => {}
                }
                // …otherwise run a queued job — any CGU's — rather than
                // parking this core while the pool drains (the same
                // work-while-you-wait as cgupool's `run_until`).
                match fn_pool_pop(pool) {
                    Some(GMsg { i, mut j, done: d }) => {
                        let sh = j.sh.clone();
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            with_tls_clctx(|wcl| run_job(&mut j, wcl, &sh));
                            j
                        }));
                        let _ = d.send((i, r));
                    }
                    None => {
                        // Queue and channel both empty — a queued job can
                        // still land (producers stream), and another CGU's
                        // cgupool work may be runnable. Steal one before
                        // parking on our own results.
                        if cgu_steal() {
                            continue;
                        }
                        match drx.recv() {
                            Ok((i, Ok(j))) => {
                                done.insert(i, j);
                                got += 1;
                                drain(&mut done, &sent, &mut next, &mut out);
                            }
                            Ok((_, Err(p))) => std::panic::resume_unwind(p),
                            Err(e) => panic!("fn pool disconnected: {e}"),
                        }
                    }
                }
            }
            // `out` is in produce order (parallel produce streams
            // biggest-first for the drain tail); phase (C) emission must
            // follow declaration order or the object's function/data layout
            // — and therefore its bytes — depend on the scheduling order.
            // `out[k]` is the job produced as the k-th of `sent`, so the
            // declaration index of `out[k]` is `sent[k]`: sorting the
            // positions by that key restores the order the serial path
            // produces natively. (`consume` already ran in produce order —
            // streaming consumers are unaffected.)
            let mut perm: Vec<usize> = (0..out.len()).collect();
            perm.sort_by_key(|&k| sent[k]);
            let mut ord: Vec<Option<FnJob>> = out.into_iter().map(Some).collect();
            let mut resorted = Vec::with_capacity(perm.len());
            for k in perm {
                resorted.push(ord[k].take().unwrap());
            }
            resorted
        }
    };
    pliron_cfg::trace("*phaseB*", tpb.elapsed().as_secs_f64() * 1e3, name);
    jobs
}

// PLIRON: conservative per-CGU planner for one-leaf 256-bit AVX2 vectors.
//
// Type leaves are a property of the pliron type, not of an individual
// function, so a type may be widened only if every use of it in this CGU is
// inside AVX2-enabled code. The scan additionally rejects vector types in
// non-local/address-taken function signatures (their machine ABI may be
// fixed outside this CGU) and operations without a known 256-bit x64
// lowering. This is deliberately conservative: a missed type simply keeps
// the old pair-of-xmm representation.
fn avx2_lane_bits(ctx: &Context, e: TypeHandle) -> Option<u32> {
    match classify(ctx, e) {
        TyK::Int(w @ (8 | 16 | 32 | 64)) => Some(w),
        TyK::F32 => Some(32),
        TyK::F64 => Some(64),
        _ => None,
    }
}

fn collect_vec256(ctx: &Context, ty: TypeHandle, out: &mut FxHashSet<(TypeHandle, u64)>) {
    match classify(ctx, ty) {
        TyK::Vector(e, n) if crate::types::wide_avx2_candidate(ctx, e, n as u64) => {
            out.insert((e, n as u64));
        }
        TyK::Array(e, _) => collect_vec256(ctx, e, out),
        TyK::Struct(fs, _) => {
            for f in fs {
                collect_vec256(ctx, f, out);
            }
        }
        _ => {}
    }
}

/// `collect_vec256`'s keys for `ty`, memoized: they depend on the type
/// alone.
fn vec256_keys<'m>(
    ctx: &Context,
    memo: &'m mut FxHashMap<TypeHandle, SmallVec<[(TypeHandle, u64); 2]>>,
    ty: TypeHandle,
) -> &'m [(TypeHandle, u64)] {
    memo.entry(ty).or_insert_with(|| {
        let mut s = FxHashSet::default();
        collect_vec256(ctx, ty, &mut s);
        s.into_iter().collect()
    })
}

fn avx2_wide_intrinsic_ok(n: &str, lane: u32) -> bool {
    if n.starts_with("pliron.vcmp.") || n.starts_with("pliron.vshuffle.") {
        return true;
    }
    // AVX2 has a direct signed i32x8 -> f32x8 convert. Wider integer lanes
    // and unsigned lanes need multi-instruction sequences rather than this
    // native widening fast path.
    if n == "pliron.vfcvt_from_sint" {
        return lane == 32;
    }
    if matches!(
        n,
        "pliron.vbitselect"
            | "pliron.vhigh_bits"
            | "pliron.vfmin_x86"
            | "pliron.vfmax_x86"
            | "pliron.vpshufb"
            | "pliron.vswizzle"
            | "pliron.vcvtt_s32"
            | "pliron.vsplat"
            | "pliron.vconcat"
            | "pliron.vextract_lo"
            | "pliron.vextract_hi"
            | "pliron.vshl"
            | "pliron.vshr.u"
            | "pliron.vshr.s"
            | "pliron.vsadd_sat"
            | "pliron.vuadd_sat"
            | "pliron.vssub_sat"
            | "pliron.vusub_sat"
            | "pliron.vsmin"
            | "pliron.vsmax"
            | "pliron.vumin"
            | "pliron.vumax"
    ) {
        return true;
    }
    [
        "llvm.sqrt",
        "llvm.fabs",
        "llvm.floor",
        "llvm.ceil",
        "llvm.trunc",
        "llvm.roundeven",
        "llvm.minnum",
        "llvm.maxnum",
        "llvm.minimumnum",
        "llvm.maximumnum",
        "llvm.fma",
        "llvm.fmuladd",
    ]
    .iter()
    .any(|k| n == *k || n.strip_prefix(k).is_some_and(|r| r.starts_with('.')))
}

fn avx2_wide_op_ok(ctx: &Context, op: Ptr<Operation>, key: (TypeHandle, u64)) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    if any!(
        LoadOp, StoreOp, FreezeOp, BrOp, CondBrOp, ReturnOp, ConstantOp, ZeroOp, PoisonOp,
        UndefOp, ExtractValueOp, InsertValueOp, ExtractElementOp, InsertElementOp, BitcastOp,
        SelectOp, AddOp, SubOp, AndOp, OrOp, XorOp, ICmpOp, FAddOp, FSubOp, FMulOp, FDivOp,
        FNegOp, FCmpOp
    ) {
        return true;
    }
    let lane = avx2_lane_bits(ctx, key.0).unwrap_or(0);
    // AVX2 has no byte-lane vector multiply or byte-lane vector shift.
    if any!(MulOp) {
        return matches!(lane, 16 | 32);
    }
    if any!(ShlOp, LShrOp, AShrOp) {
        return matches!(lane, 16 | 32 | 64);
    }
    if let Some(c) = Operation::get_op::<CallIntrinsicOp>(op, ctx) {
        let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
        return avx2_wide_intrinsic_ok(&n, lane);
    }
    false
}

fn avx1_wide_op_ok(ctx: &Context, op: Ptr<Operation>, key: (TypeHandle, u64)) -> bool {
    let lane = avx2_lane_bits(ctx, key.0).unwrap_or(0);
    if !matches!(lane, 32 | 64) {
        return false;
    }
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    if any!(
        LoadOp, StoreOp, FreezeOp, BrOp, CondBrOp, ReturnOp, ConstantOp, ZeroOp, PoisonOp,
        UndefOp, ExtractValueOp, InsertValueOp, ExtractElementOp, InsertElementOp, BitcastOp,
        AndOp, OrOp, XorOp, FAddOp, FSubOp, FMulOp, FDivOp, FNegOp
    ) {
        return true;
    }
    if let Some(c) = Operation::get_op::<CallIntrinsicOp>(op, ctx) {
        let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
        if n.starts_with("pliron.vshuffle.")
            || matches!(
                n.as_str(),
                "pliron.vsplat" | "pliron.vconcat" | "pliron.vextract_lo" | "pliron.vextract_hi"
            )
        {
            return true;
        }
        return [
            "llvm.sqrt",
            "llvm.fabs",
            "llvm.floor",
            "llvm.ceil",
            "llvm.trunc",
            "llvm.roundeven",
            "llvm.fma",
            "llvm.fmuladd",
        ]
        .iter()
        .any(|k| n == *k || n.strip_prefix(k).is_some_and(|r| r.starts_with('.')));
    }
    false
}

/// `taken` is `address_taken(ctx, st)`, computed here on first need and
/// left for the caller's `internal_fns_with`.
fn scan_avx2_wide(
    ctx: &Context,
    st: &State,
    isa: &Arc<dyn TargetIsa>,
    taken: &mut Option<rustc_hash::FxHashSet<String>>,
) -> std::collections::HashSet<(TypeHandle, u64)> {
    if isa.triple().architecture != target_lexicon::Architecture::X86_64
        || !crate::env_is("PLIRON_AVX2_YMM", "1")
    {
        return Default::default();
    }
    let avx1_on = crate::env_is("PLIRON_AVX1_YMM", "1");
    let base_avx2 = isa
        .isa_flags()
        .iter()
        .find(|f| f.name == "has_avx2")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let base_avx = isa
        .isa_flags()
        .iter()
        .find(|f| f.name == "has_avx")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let taken: &rustc_hash::FxHashSet<String> = taken.get_or_insert_with(|| address_taken(ctx, st));
    // `collect_vec256` per type, once: every operand and result of every
    // op asks, and a CGU uses a few hundred types.
    let mut vmemo: FxHashMap<TypeHandle, SmallVec<[(TypeHandle, u64); 2]>> = FxHashMap::default();
    let mut ok: std::collections::HashMap<(TypeHandle, u64), bool> = Default::default();
    // Representation-equivalence edges. A bitcast (or a mixed-type vector
    // operation) is valid only when all of its vector types choose the same
    // leaf width; widening one side while another use narrows the other makes
    // a width-mismatched CLIF bitcast. Union every key occurring together and
    // apply the component-wide conjunction below.
    let mut links: std::collections::HashMap<(TypeHandle, u64), Vec<(TypeHandle, u64)>> = Default::default();
    fn note(
        ctx: &Context,
        ok: &mut std::collections::HashMap<(TypeHandle, u64), bool>,
        ty: TypeHandle,
        good: bool,
    ) {
        let mut keys = FxHashSet::default();
        collect_vec256(ctx, ty, &mut keys);
        for k in keys {
            *ok.entry(k).or_insert(true) &= good;
        }
    }
    for (name, f) in &st.funcs {
        if !has_body(ctx, f.op) {
            continue;
        }
        let avx2 = base_avx2 || f.target_features & crate::iropt::state::tf::AVX2 != 0;
        let avx1 = base_avx || f.target_features & crate::iropt::state::tf::AVX != 0;
        // A vector in a signature crosses a machine ABI boundary. Permit it
        // only for local AVX/AVX2 functions whose address cannot escape; the use
        // scan below still rejects a baseline caller in this CGU.
        if let TyK::Func(ret, args, _) = classify(ctx, f.ty) {
            let sig_ok = (avx2 || (avx1_on && avx1))
                && f.linkage == Linkage::Local
                && !taken.contains(name)
                && !st.xdedup_cands.contains_key(name.as_str());
            for t in args.into_iter().chain([ret]) {
                note(ctx, &mut ok, t, sig_ok);
            }
        }
        for r in f.op.deref(ctx).regions(ctx) {
            for b in r.deref(ctx).iter(ctx) {
                for op in b.deref(ctx).iter(ctx) {
                    let o = op.deref(ctx);
                    let mut keys = FxHashSet::default();
                    for v in o.operands(ctx).chain(o.results(ctx)) {
                        keys.extend(vec256_keys(ctx, &mut vmemo, v.get_type(ctx)).iter().copied());
                    }
                    drop(o);
                    if keys.is_empty() {
                        continue;
                    }
                    let ks: Vec<_> = keys.iter().copied().collect();
                    for &k in &ks {
                        links.entry(k).or_default().extend(ks.iter().copied().filter(|&x| x != k));
                        let good = if avx2 {
                            avx2_wide_op_ok(ctx, op, k)
                        } else if avx1_on && avx1 {
                            avx1_wide_op_ok(ctx, op, k)
                        } else {
                            false
                        };
                        *ok.entry(k).or_insert(true) &= good;
                    }
                }
            }
        }
    }
    // Propagate each key's verdict across its representation-equivalence
    // component with a small fixed-point scan (these components are tiny).
    loop {
        let mut changed = false;
        for (k, ns) in &links {
            if !ok.get(k).copied().unwrap_or(true) {
                for n in ns {
                    if let Some(g) = ok.get_mut(n).filter(|g| **g) {
                        *g = false;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    ok.into_iter()
        .filter_map(|(k, good)| good.then_some(k))
        .collect()
}

/// Per-function 256-bit widening for ABI-local types: a function with `avx`
/// (or `avx2`) can keep `f64x4`/`f32x8` (and bitcast-linked `i64x4`/`i32x8`) in
/// `ymm` even when another function in the same CGU (e.g., baseline
/// `Iterator::collect::<Box<[__m256d]>>`) touches the same type, as long as
/// no value of that type crosses this function's own signature or any call
/// site inside it (where `avx1_wide_op_ok`/`avx2_wide_op_ok` both return false).
fn per_fn_wide_avx(
    ctx: &Context,
    f: &crate::iropt::state::FuncInfo,
    isa: &Arc<dyn TargetIsa>,
    cgu_wide: &std::collections::HashSet<(TypeHandle, u64)>,
) -> Option<std::collections::HashSet<(TypeHandle, u64)>> {
    if isa.triple().architecture != target_lexicon::Architecture::X86_64
        || !crate::env_is("PLIRON_AVX2_YMM", "1")
        || !crate::env_is("PLIRON_AVX1_YMM", "1")
        || !has_body(ctx, f.op)
    {
        return None;
    }
    let base_avx2 = isa
        .isa_flags()
        .iter()
        .find(|fl| fl.name == "has_avx2")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let base_avx = isa
        .isa_flags()
        .iter()
        .find(|fl| fl.name == "has_avx")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let avx2 = base_avx2 || f.target_features & crate::iropt::state::tf::AVX2 != 0;
    let avx1 = base_avx || f.target_features & crate::iropt::state::tf::AVX != 0;
    if !avx2 && !avx1 {
        return None;
    }
    let mut ok: std::collections::HashMap<(TypeHandle, u64), bool> = Default::default();
    let mut links: std::collections::HashMap<(TypeHandle, u64), Vec<(TypeHandle, u64)>> =
        Default::default();
    if let TyK::Func(ret, args, _) = classify(ctx, f.ty) {
        let mut sig_keys = FxHashSet::default();
        for t in args.into_iter().chain([ret]) {
            collect_vec256(ctx, t, &mut sig_keys);
        }
        for k in sig_keys {
            ok.insert(k, false);
        }
    }
    for r in f.op.deref(ctx).regions(ctx) {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                let o = op.deref(ctx);
                let mut keys = FxHashSet::default();
                for v in o.operands(ctx).chain(o.results(ctx)) {
                    collect_vec256(ctx, v.get_type(ctx), &mut keys);
                }
                if keys.is_empty() {
                    continue;
                }
                let ks: Vec<_> = keys.iter().copied().collect();
                for &k in &ks {
                    links
                        .entry(k)
                        .or_default()
                        .extend(ks.iter().copied().filter(|&x| x != k));
                    let good = if avx2 {
                        avx2_wide_op_ok(ctx, op, k)
                    } else {
                        avx1_wide_op_ok(ctx, op, k)
                    };
                    *ok.entry(k).or_insert(true) &= good;
                }
            }
        }
    }
    if ok.is_empty() {
        return None;
    }
    loop {
        let mut changed = false;
        for (k, ns) in &links {
            if !ok.get(k).copied().unwrap_or(true) {
                for n in ns {
                    if let Some(g) = ok.get_mut(n).filter(|g| **g) {
                        *g = false;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let extra: Vec<_> = ok
        .into_iter()
        .filter_map(|(k, good)| (good && !cgu_wide.contains(&k)).then_some(k))
        .collect();
    if extra.is_empty() {
        return None;
    }
    let mut merged = cgu_wide.clone();
    merged.extend(extra);
    Some(merged)
}

/// Declare and define every function and global of `ctx`'s module in `m`
/// (an `ObjectModule`, a `JITModule`, ...).
#[allow(clippy::too_many_arguments)]
// r[impl native.obj.align]
/// `PLIRON_MERGEFN`: which functions of a CGU become aliases of which
/// (`alias -> target`). Two functions merge when their `merge_key`s are
/// equal, with a reference to the function itself read as `SELF` and a
/// reference to a function already merged read as its target: as LLVM's
/// `FunctionComparator`, a call to `x` and a call to an identical `y` that
/// becomes an alias of `x` execute the same code, so their callers merge in
/// the next round, and so do two recursive functions that differ only in
/// calling themselves. Each round is one linear pass over the CGU's code;
/// the merged set only grows, and the loop stops when a round adds nothing
/// (at most `MAX_ROUNDS`). Only symbols that cannot be preempted or
/// discarded on their own take part (`Local`, `Hidden`, `Export`: an alias
/// into a weak or COMDAT body would go with it).
fn merge_plan(jobs: &[FnJob], emit: &[usize], m: &dyn Module) -> FxHashMap<FuncId, FuncId> {
    const MAX_ROUNDS: usize = 6;
    let cands: Vec<(&FnJob, Vec<cranelift_module::ModuleReloc>)> = emit
        .iter()
        .map(|&i| &jobs[i])
        .filter(|j| {
            j.code.is_some()
                && matches!(
                    m.declarations().get_function_decl(j.id).linkage,
                    cranelift_module::Linkage::Local
                        | cranelift_module::Linkage::Hidden
                        | cranelift_module::Linkage::Export
                )
        })
        .map(|j| {
            let code = j.code.as_ref().unwrap();
            let relocs = code
                .buffer
                .relocs()
                .iter()
                .map(|r| cranelift_module::ModuleReloc::from_mach_reloc(r, &j.func, j.id))
                .collect();
            (j, relocs)
        })
        .collect();
    // A key starts with the alignment, the code length and the code bytes,
    // so two keys can be equal only when those are: a function whose
    // bytes no other candidate shares never merges and is never merged
    // into, and its key (relocations, unwind and call sites formatted)
    // need not be built in any round.
    let aligns: Vec<u64> = cands
        .iter()
        .map(|(j, _)| u64::from(j.code.as_ref().unwrap().buffer.min_alignment).max(j.align))
        .collect();
    let mut groups: FxHashMap<(u64, &[u8]), u32> = FxHashMap::default();
    for ((j, _), &a) in cands.iter().zip(&aligns) {
        *groups.entry((a, j.code.as_ref().unwrap().buffer.data())).or_insert(0) += 1;
    }
    let shared: Vec<bool> = cands
        .iter()
        .zip(&aligns)
        .map(|((j, _), &a)| groups[&(a, j.code.as_ref().unwrap().buffer.data())] > 1)
        .collect();
    drop(groups);
    let mut canon: FxHashMap<FuncId, FuncId> = FxHashMap::default();
    for _ in 0..MAX_ROUNDS {
        let mut seen: FxHashMap<Vec<u8>, FuncId> = FxHashMap::default();
        let mut next: FxHashMap<FuncId, FuncId> = FxHashMap::default();
        for (((j, relocs), &align), _) in cands.iter().zip(&aligns).zip(&shared).filter(|(_, s)| **s) {
            let code = j.code.as_ref().unwrap();
            match seen.entry(merge_key(code, relocs, align, j.id, &canon)) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    next.insert(j.id, *e.get());
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(j.id);
                }
            }
        }
        let grew = next.len() > canon.len();
        canon = next;
        if !grew {
            break;
        }
    }
    canon
}

/// `PLIRON_MERGEFN`: everything of a compiled function that reaches the
/// object, as one key: bytes, alignment, relocations (offset, kind, target,
/// addend; a target in `canon` is written as the function it merges into,
/// the function `me` itself as `SELF`), and the unwind instructions, frame
/// layout and call sites from which `eh::add_function` builds the FDE and
/// LSDA.
fn merge_key(
    code: &cranelift_codegen::CompiledCode,
    relocs: &[cranelift_module::ModuleReloc],
    align: u64,
    me: FuncId,
    canon: &FxHashMap<FuncId, FuncId>,
) -> Vec<u8> {
    use cranelift_module::ModuleRelocTarget as T;
    use std::fmt::Write;
    let data = code.buffer.data();
    let mut k = Vec::with_capacity(data.len() + 16 + 48 * relocs.len());
    k.extend_from_slice(&align.to_le_bytes());
    k.extend_from_slice(&(data.len() as u64).to_le_bytes());
    k.extend_from_slice(data);
    let canon_fn = |f: FuncId| -> Option<FuncId> {
        (f != me).then(|| canon.get(&f).copied().unwrap_or(f))
    };
    let mut s = String::new();
    for r in relocs {
        let _ = write!(s, "{}:{:?}:", r.offset, r.kind);
        match &r.name {
            &T::User { namespace: 0, index } => match canon_fn(FuncId::from_u32(index)) {
                Some(f) => {
                    let _ = write!(s, "fn{}", f.as_u32());
                }
                None => s.push_str("SELF"),
            },
            &T::FunctionOffset(f, off) => match canon_fn(f) {
                Some(f) => {
                    let _ = write!(s, "fn{}+{off}", f.as_u32());
                }
                None => {
                    let _ = write!(s, "SELF+{off}");
                }
            },
            other => {
                let _ = write!(s, "{other:?}");
            }
        }
        let _ = write!(s, ":{};", r.addend);
    }
    // `PLIRON_X64_CONSTRO`: constants out of line are relocations too; two
    // bodies that differ only in a mask are different functions.
    let pool = code.buffer.const_pool();
    for r in code.buffer.const_refs() {
        let (bytes, align) = &pool[r.constant as usize];
        let _ = write!(s, "c{}:{}:{align}:{bytes:?};", r.offset, r.addend);
    }
    let _ = write!(s, "|{:?}|", code.buffer.unwind_info());
    // The frame layout's slot map is a `SecondaryMap`: its `Debug` prints
    // the backing vector, whose trailing default entries a serde round trip
    // drops (a compile replayed by `PLIRON_CODECACHE`; a function with one
    // stack slot, at offset 0, loses it), while its equality ignores them.
    // Written up to the last non-default slot, so a replayed compile keys as
    // the fresh one does: with `{:?}` a hit never merged with a freshly
    // compiled twin, and which twin hit in a cold build was a race.
    match code.buffer.frame_layout() {
        None => s.push_str("-|"),
        Some(fl) => {
            let slots: Vec<_> = fl.stackslots.values().collect();
            let n = slots
                .iter()
                .rposition(|v| **v != Default::default())
                .map_or(0, |i| i + 1);
            let _ = write!(s, "{}:{:?}|", fl.frame_to_fp_offset, &slots[..n]);
        }
    }
    for cs in code.buffer.call_sites() {
        let _ = write!(s, "{}:{:?};", cs.ret_addr, cs.exception_handlers);
    }
    k.extend_from_slice(s.as_bytes());
    k
}

pub fn lower_module(
    m: &mut dyn Module,
    unwind: bool,
    hot: bool,
    ctx_slot: &mut CtxSlot<'_>,
    st: &mut State,
    isa: &Arc<dyn TargetIsa>,
    name: &str,
    host: &dyn Host,
) -> Lowered {
    lower_module_with_eh(m, unwind, true, hot, ctx_slot, st, isa, name, host)
}

#[allow(clippy::too_many_arguments)]
pub fn lower_module_with_eh(
    m: &mut dyn Module,
    unwind: bool,
    emit_eh: bool,
    hot: bool,
    ctx_slot: &mut CtxSlot<'_>,
    st: &mut State,
    isa: &Arc<dyn TargetIsa>,
    name: &str,
    host: &dyn Host,
) -> Lowered {
    let ctx: &Context = ctx_slot.get();
    va_tramps_push();
    // `address_taken` for `scan_avx2_wide` and `internal_fns`: nothing
    // between the two changes the IR.
    let mut taken0: Option<rustc_hash::FxHashSet<String>> = None;
    let cgu_wide = scan_avx2_wide(ctx, st, isa, &mut taken0);
    crate::types::set_wide_avx2(cgu_wide.clone());
    st.leaf_memo.borrow_mut().clear();
    let macho = isa.triple().binary_format == target_lexicon::BinaryFormat::Macho;
    let cc = isa.default_call_conv();
    STRUCT_ARG_OK.store(
        isa.triple().architecture == target_lexicon::Architecture::X86_64
            && isa.triple().operating_system != target_lexicon::OperatingSystem::Windows,
        std::sync::atomic::Ordering::Relaxed,
    );
    let tpde_on = st.unopt
        && !hot
        && isa.triple().architecture == target_lexicon::Architecture::X86_64
        && isa.triple().binary_format == target_lexicon::BinaryFormat::Elf
        && !crate::env_is("PLIRON_TPDE", "0")
        && !crate::env_is("PLIRON_SM_POISON", "1")
        && !crate::env_set("PLIRON_CLIF")
        && !crate::env_is("PLIRON_VERIFY", "1")
        && !crate::env_is("PLIRON_RA_CHECK", "1");
    let mut internal = if tpde_on {
        FxHashSet::default()
    } else {
        internal_fns_with(ctx, st, taken0.take())
    };
    if matches!(
        isa.triple().architecture,
        target_lexicon::Architecture::Aarch64(_)
    ) {
        // aarch64 has no StructReturn support for the tail CC: sret functions
        // that sret2reg didn't convert keep the platform ABI.
        internal.retain(|n| {
            !st.funcs[n]
                .exts
                .params
                .contains(&crate::context::ArgExt::SRet)
        });
    }
    let cc_of = |n: &str| {
        if internal.contains(n) || is_tail_fn(isa.triple(), &st.funcs[n]) {
            CallConv::Tail
        } else {
            cc
        }
    };
    let mut ids: FxHashMap<String, Sym> = FxHashMap::default();
    let mut verbatim_syms: Vec<String> = Vec::new();
    let mut hot_bodies: FxHashMap<String, FuncId> = FxHashMap::default();
    let mut hot_asm = String::new();
    for (n, f) in &st.funcs {
        if st.dead_fns.contains(n) {
            continue;
        }
        if n.starts_with("__pliron_bb") {
            // black_box barrier stubs: calls become CLIF `black_box` ops,
            // so no symbol is ever emitted — but a declared Import still
            // lands in the object symbol table, and MSVC link demands a
            // definition for every UNDEF entry in a linked object.
            continue;
        }
        let sig = make_sig(ctx, f.ty, &f.exts, cc_of(n));
        let mut l = f.linkage;
        if l == Linkage::Import && has_body(ctx, f.op) {
            l = Linkage::Export;
        }
        if hot && has_body(ctx, f.op) && crate::hot::patchable(n) {
            let body = m
                .declare_function(&crate::hot::body_name(n), Linkage::Hidden, &sig)
                .unwrap();
            let thunk = m
                .declare_function(crate::obj_sym(n), Linkage::Import, &sig)
                .unwrap();
            hot_bodies.insert(n.clone(), body);
            hot_asm.push_str(&crate::hot::thunk_asm(
                n,
                l,
                macho,
                isa.triple().architecture == target_lexicon::Architecture::X86_64,
            ));
            ids.insert(n.clone(), Sym::F(thunk, f.ty));
            continue;
        }
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::lower", declfn = %n, ?l, ?sig);
        }
        let decl_sym = if l == Linkage::Import {
            st.xdedup_import_alias
                .get(n.as_str())
                .map_or(n.as_str(), String::as_str)
        } else {
            n.as_str()
        };
        let id = m
            .declare_function(crate::obj_sym(decl_sym), l, &sig)
            .unwrap_or_else(|e| panic!("declare {n} (as {decl_sym}): {e}"));
        if n.starts_with('\x01') {
            verbatim_syms.push(n.clone());
        }
        ids.insert(n.clone(), Sym::F(id, f.ty));
    }
    for (n, g) in &st.globals {
        if ids.contains_key(n) {
            continue;
        }
        let l = if g.linkage == Linkage::Import && g.init.is_some() {
            Linkage::Export
        } else {
            g.linkage
        };
        // Mach-O custom sections are emitted by emit_merged_custom_sections
        // post-finish, so declare them Import to satisfy finish()'s
        // defined-symbol check.
        let l = if macho && g.section.is_some() && g.init.is_some() {
            Linkage::Import
        } else {
            l
        };
        let id = m
            .declare_data(crate::obj_sym(n), l, g.mutable, g.tls)
            .unwrap_or_else(|e| panic!("declare {n}: {e}"));
        if n.starts_with('\x01') {
            verbatim_syms.push(n.clone());
        }
        ids.insert(n.clone(), Sym::D(id, g.tls));
    }

    // Windows has no landingpad unwinder for us to catch in, so COFF EH is
    // emulated like the wasm backend: a TLS flag word (`__pliron_eh`,
    // defined by the allocator module) checked after every call; a "throw"
    // sets it and unwinds by early-return. Real SEH can still unwind through
    // our frames via `.pdata`/`.xdata` (see eh/mod.rs).
    let eh_data = if unwind && isa.triple().binary_format == target_lexicon::BinaryFormat::Coff {
        match ids.get("__pliron_eh") {
            Some(&Sym::D(id, _)) => Some(id),
            _ => Some(
                m.declare_data("__pliron_eh", Linkage::Import, true, true)
                    .unwrap(),
            ),
        }
    } else {
        None
    };

    let personality = if st.eh_personality.is_empty() {
        "rust_eh_personality"
    } else {
        st.eh_personality.as_str()
    };
    let mut eh = if emit_eh {
        crate::eh::UnwindContext::new(m, true, unwind, personality)
    } else {
        crate::eh::UnwindContext::disabled()
    };
    let cfg = m.target_config();
    // The passes' `Target` came from rustc (or is the embedder's
    // `State::default()`, the host); the ISA came from the same session.
    // A mismatch means a `State` built for another target.
    assert!(
        st.target.same_machine(&crate::target::of_isa(&**isa)),
        "State::target {:?} does not describe the ISA this module is lowered for",
        st.target
    );
    let mut fbc = FunctionBuilderContext::new();
    let mut clctx = m.make_context();
    let mut stats = crate::pipeline::Stats::default();
    let fn_flags = crate::pipeline::FnFlags {
        jumpthread: st.jumpthread,
        unreach: st.unreach,
        peep: st.peep,
        tailmerge: st.tailmerge,
        taildup: st.taildup,
        tailrec: st.tailrec,
        loadfwd: st.loadfwd,
        slot_dse: st.slot_dse,
        dse: st.dse,
        indvars: st.indvars,
        licm: st.licm,
        loopidiom: st.loopidiom,
        loopvec: st.loopvec,
        bcheck: st.bcheck,
        slp: st.slp,
        keep_dbg_slots: st.dbg.as_ref().is_some_and(|d| d.keep_slots),
    };
    let simd = matches!(
        isa.triple().architecture,
        target_lexicon::Architecture::Aarch64(_) | target_lexicon::Architecture::X86_64
    );
    let x64 = isa.triple().architecture == target_lexicon::Architecture::X86_64;
    // 64-bit vector compares are cheap on aarch64 and with sse4.2
    // (`pcmpgtq`); the SSE2 i64 expansion is ~10 insts per compare.
    let cmp64 = !x64 || host.sse42();
    // `PLIRON_VERIFY=full` verifies after every pass. Any other truthy
    // value verifies once after the pipeline: on failure the function is
    // restored from a pre-pipeline snapshot and re-run with per-pass
    // verification, so attribution costs a retry only when something
    // actually broke.
    let verify_env = crate::env_set("PLIRON_VERIFY");
    let verify_full_env = crate::env_is("PLIRON_VERIFY", "full");
    let noret_trap = crate::env_is("PLIRON_NORETTRAP", "1");
    let _slo = tracing::info_span!(target: "pliron::phase", "lowerobj", cgu = name).entered();
    let hprof = host.prof();
    let _pglo = hprof.activity("pliron_lowerobj", None);
    // Phase (A): pliron → CLIF lowering. Serial — `FnLower` reads the
    // pliron `Context`, which is RefCell-interned and not shareable.
    // Each finished `FnJob` is fully self-contained though, so the (B)
    // worker pool starts draining as soon as the first job lands rather
    // than waiting for the last lowering: jobs stream over a channel
    // and phase (B)'s wall hides behind phase (A)'s serial walk. Serial
    // when `PLIRON_OPT_BISECT` is set (the bisect counter must number
    // pass applications deterministically) or `PLIRON_PAR` overrides.
    // r[impl clif.lower.serial]
    let par = crate::env_get("PLIRON_PAR").and_then(|v| v.parse::<usize>().ok());
    let nthreads = if crate::config::bisect_limit().is_some() || par == Some(0) {
        1
    } else {
        par.unwrap_or_else(default_par)
            .min(st.funcs.len().max(1))
            .max(1)
    };
    let _sfl = tracing::info_span!(target: "pliron::phase", "fnlower").entered();
    let _pgfl = hprof.activity("pliron_fnlower", None);
    let tpa = std::time::Instant::now();
    // `oi` stays the declaration index so results can be re-ordered for
    // phase (C) even though production streams biggest-first: the drain
    // after the last lowering is bound by the largest fn still queued,
    // so feeding megafunctions early keeps it short. Block count is a
    // rough size proxy — cheap to take and close enough for scheduling.
    let mut order: Vec<(usize, (&String, &crate::iropt::state::FuncInfo))> = st
        .funcs
        .iter()
        .enumerate()
        .filter(|(_, (n, f))| has_body(ctx, f.op) && !st.dead_fns.contains(n))
        .collect();
    if nthreads > 1 {
        order.sort_unstable_by_key(|(_, (_, f))| {
            std::cmp::Reverse(
                f.op.deref(ctx)
                    .regions(ctx)
                    .next()
                    .map(|r| r.deref(ctx).iter(ctx).count())
                    .unwrap_or(0),
            )
        });
    }
    let mut t_lower = std::time::Duration::ZERO;
    let mut t_fin = std::time::Duration::ZERO;
    let mut scratch = FlScratch::default();
    // FuncId -> symbol table for corpus name maps. Built before
    // `produce` borrows `m` — libcall stubs `FnLower` declares mid-lower
    // get empty entries (`fn_names.get` stays bounds-safe).
    let mut fn_names: Vec<String> = Vec::new();
    for (id, d) in m.declarations().get_functions() {
        if fn_names.len() <= id.index() {
            fn_names.resize(id.index() + 1, String::new());
        }
        fn_names[id.index()] = d.name.clone().unwrap_or_default();
    }
    // `PLIRON_LOWERFREE`: everything below phase (A) that reads `ctx` or a
    // job's CLIF body is `-g`-only: the constant pieces of variables
    // (`dbg_const_pieces`, `ctx.dbg_notes`) and each function's variable
    // slots (`dbg_slot_vars`, its CLIF). `PLIRON_LOWERFREE_DBG` takes both
    // early (the pieces before the release, the slots before a job sheds
    // its body), so a `-g` build frees the `Context` too.
    let free_ctx = lowerfree() && (st.dbg.is_none() || lowerfree_dbg());
    let mut dbg_consts = None;
    // `PLIRON_FASTCC` (aarch64, default on via `DEFAULT_ON`; `=0` off):
    // per-callee clobber sets, see [`fastcc_compile`]. Off under hot
    // reload (calls go through patchable thunks) and in instrumented PGO
    // builds.
    let fastcc = crate::env_is("PLIRON_FASTCC", "1")
        && matches!(isa.triple().architecture, target_lexicon::Architecture::Aarch64(_))
        // Validated on Mach-O and ELF only.
        && isa.triple().operating_system != target_lexicon::OperatingSystem::Windows
        && !hot
        && !crate::env_set("PLIRON_HOT")
        && !crate::env_set("PLIRON_PGO");
    // Callees that may get a reduced set: a direct call in this object
    // can only bind to the body compiled here. That is internal linkage,
    // and a strong hidden definition (`Linkage::Hidden`: a function
    // shared between this crate's CGUs; the symbol cannot be interposed
    // and is never reached through a PLT resolver —
    // `PLIRON_FASTCC_HIDDEN=0` leaves these out). Not `Export` (an ELF
    // dylib may bind it lazily through the PLT, whose resolver preserves
    // only the argument registers) and not `Preemptible`. Not variadic.
    // Whether the address is taken does not matter: only direct calls
    // consume a set and the callee's own code is unchanged.
    let fastcc_ok: FxHashSet<u32> = if fastcc {
        let hidden = !crate::env_is("PLIRON_FASTCC_HIDDEN", "0");
        st.funcs
            .iter()
            .filter(|(n, f)| {
                (f.linkage == Linkage::Local || (hidden && f.linkage == Linkage::Hidden))
                    && has_body(ctx, f.op)
                    && !matches!(classify(ctx, f.ty), TyK::Func(_, _, true))
                    && !st.dead_fns.contains(n.as_str())
            })
            .filter_map(|(n, _)| match ids.get(n.as_str()) {
                Some(Sym::F(id, _)) => Some(id.as_u32()),
                _ => None,
            })
            .collect()
    } else {
        FxHashSet::default()
    };
    let fn_isas = build_fn_isas(&isa, st);
    // Read-only job inputs, owned so `FnJob`s are `'static` and can ride
    // the process-wide pool.
    let shared = Arc::new(JobShared {
        dbg: st.dbg.is_some(),
        isa: isa.clone(),
        fn_isas,
        target: st.target,
        tcfg: cfg,
        simd,
        x64,
        cmp64,
        has_eh: eh_data.is_some(),
        verify_env,
        verify_full_env,
        fn_flags,
        region_parent: st.region_parent.clone(),
        prof: hprof.clone(),
        fn_names,
        wasm: false,
        shed: free_ctx,
        const_tables: const_tables(ctx, st, &ids),
        fastcc,
    });
    // `PLIRON_DEFERDEAD` (`=0` disables): emit-only `xcgu` copies (`dead_unopt`: no
    // caller `direct_callee` or `address_taken` can see) lower last, and
    // only if a function lowered before them — or a data initializer —
    // actually references them; the rest get a one-`trap` body (finish
    // demands a definition for every declared local, and nothing in or
    // out of this object can call it). Safe by construction: a reference
    // the IR-level scans miss still shows up in the CLIF.
    let mut deferred: Vec<(usize, (&String, &crate::iropt::state::FuncInfo))> = Vec::new();
    if !hot && crate::pass_enabled("PLIRON_DEFERDEAD") && !st.dead_unopt.is_empty() {
        let mut data_refs: FxHashSet<&str> = FxHashSet::default();
        for g in st.globals.values() {
            if let Some(init) = g.init {
                const_syms(st, init, &mut data_refs);
            }
        }
        for (_, target, _) in &st.aliases {
            data_refs.insert(target.as_str());
        }
        order.retain(|e| {
            let (n, _) = e.1;
            let d = st.dead_unopt.contains(n.as_str())
                && st.xcgu_copies.contains(n.as_str())
                && !data_refs.contains(n.as_str());
            if d {
                deferred.push(*e);
            }
            !d
        });
    }
    let mut tpde_compiled: Vec<(FuncId, u64, String, crate::tpde::Compiled)> = Vec::new();
    let mut tpde_miss: usize = 0;
    let mut tpde_reasons: FxHashMap<&'static str, usize> = FxHashMap::default();
    let mut produce = |emit: &mut dyn FnMut(usize, FnJob)| {
        let mut queue = std::mem::take(&mut order);
        let live_n = queue.len();
        let mut referenced: FxHashSet<u32> = FxHashSet::default();
        let mut qi = 0;
        loop {
        while let Some(&(idx, (n, f))) = queue.get(qi) {
            qi += 1;
            CUR_FN.with(|c| c.borrow_mut().clone_from(n));
            let Sym::F(id, _) = ids[n] else {
                unreachable!()
            };
            let id = hot_bodies.get(n).copied().unwrap_or(id);
            if tpde_on && cc_of(n) == cc {
                let lookup = |sym: &str| -> Option<crate::tpde::SymRef> {
                    match ids.get(sym)? {
                        Sym::F(fid, _) => Some(crate::tpde::SymRef::Func(*fid, cc_of(sym) == cc)),
                        Sym::D(did, tls) => Some(crate::tpde::SymRef::Data(*did, *tls)),
                    }
                };
                match crate::tpde::try_compile(ctx, st, f, &lookup, &mut referenced) {
                    Ok(comp) => {
                        let align = st.fn_align.get(n.as_str()).copied().unwrap_or(0).max(16);
                        tpde_compiled.push((id, align, n.clone(), comp));
                        continue;
                    }
                    Err(why) => {
                        tpde_miss += 1;
                        *tpde_reasons.entry(why).or_insert(0) += 1;
                    }
                }
            }
            clctx.func.signature = make_sig(ctx, f.ty, &f.exts, cc_of(n));
            let undef: Vec<ir::Value>;
            let nonnull: FxHashSet<cranelift_codegen::ir::Value>;
            let vfacts: pliron_clif_opt::vfacts::VFacts;
            let derived: pliron_clif_opt::vmap::VMap<cranelift_codegen::ir::Value>;
            let frozen: FxHashMap<cranelift_codegen::ir::Value, u64>;
            let noalias: FxHashSet<cranelift_codegen::ir::Value>;
            let scoped_na: FxHashSet<cranelift_codegen::ir::Value>;
            let deref: FxHashMap<cranelift_codegen::ir::Value, (u64, bool)>;
            let nowrite: FxHashMap<FuncRef, bool>;
            let call_frozen: FxHashMap<FuncRef, u64>;
            let nounwind: FxHashSet<FuncRef>;
            let scoped: FxHashMap<ir::Inst, Ptr<BasicBlock>>;
            let invariant: FxHashSet<ir::Inst>;
            let operand_frozen: FxHashMap<
                cranelift_codegen::ir::Value,
                Vec<(u64, Ptr<BasicBlock>)>,
            >;
            let region_nn: FxHashMap<cranelift_codegen::ir::Value, Vec<Ptr<BasicBlock>>>;
            let block_region: FxHashMap<ir::Block, Ptr<BasicBlock>>;
            let mut prof: FxHashMap<ir::Block, u64>;
            let lifetimes: Vec<(Vec<ir::StackSlot>, Option<ir::Inst>, ir::Block, bool)>;
            let nocap: FxHashMap<(ir::Inst, u32), u64>;
            let wclean: FxHashSet<(ir::Inst, u32)>;
            let dbg_slots: pliron_clif_opt::dbglabel::DbgSlots;
            {
                let b = FunctionBuilder::new(&mut clctx.func, &mut fbc);
                let mut fl = FnLower {
                    ctx,
                    st,
                    m: &mut *m,
                    ids: &ids,
                    b,
                    vals: std::mem::take(&mut scratch.vals),
                    cconst: std::mem::take(&mut scratch.cconst),
                    blocks: std::mem::take(&mut scratch.blocks),
                    frefs: std::mem::take(&mut scratch.frefs),
                    cfrefs: std::mem::take(&mut scratch.cfrefs),
                    gvs: std::mem::take(&mut scratch.gvs),
                    terminated: false,
                    cc,
                    tcfg: cfg,
                    internal: &internal,
                    own_tail: internal.contains(n) || is_tail_fn(isa.triple(), f),
                    noret_trap,
                    noret_next: 0,
                    noret_last: 0,
                    wasm: false,
                    // Native emission legalizes vector memory ops in
                    // Cranelift regardless of the target's SIMD.
                    vec128: true,
                    fn_has_ssse3: f.target_features & crate::iropt::state::tf::SSSE3 != 0
                        || isa
                            .isa_flags()
                            .iter()
                            .any(|v| v.name == "has_ssse3" && v.as_bool() == Some(true)),
                    fn_has_avx2: f.target_features & crate::iropt::state::tf::AVX2 != 0
                        || isa
                            .isa_flags()
                            .iter()
                            .any(|v| v.name == "has_avx2" && v.as_bool() == Some(true)),
                    fn_has_fma: st.target.is_aarch64()
                        || f.target_features & crate::iropt::state::tf::FMA != 0
                        || isa
                            .isa_flags()
                            .iter()
                            .any(|v| v.name == "has_fma" && v.as_bool() == Some(true)),
                    fn_has_fp16: st.target.is_aarch64()
                        && pliron_cfg::env_is("PLIRON_A64_SCALAR_F16", "1")
                        && isa
                            .isa_flags()
                            .iter()
                            .any(|v| v.name == "has_fp16" && v.as_bool() == Some(true)),
                    fn_has_bf16: st.target.is_aarch64()
                        && pliron_cfg::env_is("PLIRON_A64_BF16", "1")
                        && isa
                            .isa_flags()
                            .iter()
                            .any(|v| v.name == "has_bf16" && v.as_bool() == Some(true)),
                    exn: None,
                    vars: std::mem::take(&mut scratch.vars),
                nonnull: FxHashSet::default(),
                    vfacts: Default::default(),
                    derived: pliron_clif_opt::vmap::VMap::default(),
                    frozen: FxHashMap::default(),
                    noalias: FxHashSet::default(),
                    scoped_na: FxHashSet::default(),
                    deref: FxHashMap::default(),
                    call_frozen: FxHashMap::default(),
                    scoped: FxHashMap::default(),
                    invariant: FxHashSet::default(),
                    block_region: FxHashMap::default(),
                    nowrite: FxHashMap::default(),
                    nounwind: FxHashSet::default(),
                    lifetimes: Vec::new(),
                    nocap: FxHashMap::default(),
                    wclean: FxHashSet::default(),
                    va_buf: None,
                    va_fids: std::mem::take(&mut scratch.va_fids),
                    eh_data,
                    eh_tls_v: None,
                    eject: None,
                    opnds: std::mem::take(&mut scratch.opnds),
                    succs: std::mem::take(&mut scratch.succs),
                    lowerfold: crate::pass_enabled("PLIRON_LOWERFOLD"),
                    ltundef: crate::env_is("PLIRON_LTUNDEF", "1"),
                    ltzero: FxHashSet::default(),
                    undef: Vec::new(),
                    ltloops: FxHashSet::default(),
                cycles: FxHashSet::default(),
                cyc_all: Default::default(),
                small_fn: false,
                    ltdom: None,
                    dbg_slots: Default::default(),
                    small_copy_fids: scratch.small_copy_fids,
                };
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::lower", lowerfn = %n);
                }
                let fn_wide = per_fn_wide_avx(ctx, f, isa, &cgu_wide);
                let restored_wide = fn_wide.is_some();
                if let Some(w) = fn_wide {
                    crate::types::set_wide_avx2(w);
                    st.leaf_memo.borrow_mut().clear();
                }
                let tl = std::time::Instant::now();
                fl.lower(f.op);
                let tl2 = tl.elapsed();
                if restored_wide {
                    crate::types::set_wide_avx2(cgu_wide.clone());
                    st.leaf_memo.borrow_mut().clear();
                }
                t_lower += tl2;
                let tl3 = std::time::Instant::now();
                // Resolve each marker's pointer to its CLIF value — safe now
                // that every def has been lowered. Untranslatable pointers
                // (promoted allocas, folded ops) just drop the marker. The
                // value is resolved to its stack slots here: by slotmerge's
                // point in the pipeline the operand is usually long dead.
                // (This has to precede `finalize`: it moves `fl.b` and keeps
                // `clctx.func` borrowed for `fl`'s whole lifetime.)
                let lt_dbg = crate::env_set("PLIRON_LT_DEBUG");
                let mut lt_dropped = FxHashMap::default();
                let slotprom_lt = crate::env_is("PLIRON_SLOTPROM_LT", "1");
                lifetimes = std::mem::take(&mut fl.lifetimes)
                    .into_iter()
                    .filter_map(|(p, size, anchor, b, start)| {
                        let r = fl
                            .vals
                            .get(&p)
                            .or_else(|| fl.cconst.get(&p))
                            .and_then(|vs| vs.first().copied())
                            .map(|v| {
                                (
                                    crate::slotmerge::marker_slots_lt(fl.b.func, v, size, slotprom_lt),
                                    anchor,
                                    b,
                                    start,
                                )
                            });
                        if lt_dbg {
                            match &r {
                                None => {
                                    *lt_dropped.entry(format!("noval {p:?}")).or_insert(0u32) += 1
                                }
                                Some((ss, ..)) if ss.is_empty() => {
                                    *lt_dropped.entry(format!("empty {p:?}")).or_insert(0u32) += 1
                                }
                                _ => {}
                            }
                        }
                        r
                    })
                    .collect();
                if lt_dbg {
                    let n: u32 = lt_dropped.values().sum();
                    let nalloc = crate::sroa::allocas(fl.ctx, f.op).len();
                    let nslots = fl.b.func.sized_stack_slots.len();
                    eprintln!(
                        "lt-debug {n}: dropped/empty {n} markers, kept {} — {nalloc} allocas ({} promoted), {nslots} slots",
                        lifetimes.len(),
                        fl.st.promoted.len(),
                    );
                    for (k, c) in lt_dropped.iter().take(40) {
                        eprintln!("lt-debug   {c}x {k}");
                    }
                }
                fl.b.finalize(cfg);
                t_fin += tl3.elapsed();
                nonnull = std::mem::take(&mut fl.nonnull);
                vfacts = std::mem::take(&mut fl.vfacts);
                derived = std::mem::take(&mut fl.derived);
                frozen = std::mem::take(&mut fl.frozen);
                noalias = std::mem::take(&mut fl.noalias);
                scoped_na = std::mem::take(&mut fl.scoped_na);
                deref = std::mem::take(&mut fl.deref);
                nowrite = std::mem::take(&mut fl.nowrite);
                call_frozen = std::mem::take(&mut fl.call_frozen);
                nounwind = std::mem::take(&mut fl.nounwind);
                scoped = std::mem::take(&mut fl.scoped);
                invariant = std::mem::take(&mut fl.invariant);
                block_region = std::mem::take(&mut fl.block_region);
                nocap = std::mem::take(&mut fl.nocap);
                wclean = std::mem::take(&mut fl.wclean);
                dbg_slots = std::mem::take(&mut fl.dbg_slots);
                undef = std::mem::take(&mut fl.undef);
                // Caller-side operands of `noalias readonly` clone params, in
                // CLIF values (`State::region_frozen_op`): `*v` is immutable
                // while the binding clone runs — loadfwd's scoped immunity.
                operand_frozen = operand_frozen_of(fl.st, &fl.vals, &fl.cconst);
                region_nn = region_nn_of(fl.st, &fl.vals, &fl.cconst);
                prof = block_region
                    .iter()
                    .filter_map(|(&cb, &rb)| st.prof_bcount.get(rb).map(|&c| (cb, c)))
                    .collect();
                // `PLIRON_PGO_COLDFN=1` (opt-in): a function the profile
                // never saw run (no nonzero block count) contributes no
                // counts at all — zero is no information, not coldness
                // evidence, and the CLIF consumers (loop passes keying on
                // `prof == Some(&0)`, placement, spill weights) must treat
                // it as unprofiled. Cold-marking a whole never-run body
                // cost tokenize +23% and, jointly with the loop passes,
                // sortw +20% exact instructions under a hashmap+hmget-only
                // profile (target/pginline-report.md).
                if pliron_cfg::env_is("PLIRON_PGO_COLDFN", "1")
                    && !prof.values().any(|&c| c > 0)
                {
                    prof.clear();
                }
                retake_scratch!(
                    scratch, fl, vals, cconst, blocks, frefs, cfrefs, gvs, vars, va_fids, opnds,
                    succs
                );
                scratch.small_copy_fids = fl.small_copy_fids;
            }
            if !deferred.is_empty() {
                referenced.extend(
                    clctx
                        .func
                        .params
                        .user_named_funcs()
                        .values()
                        .filter(|u| u.namespace == 0)
                        .map(|u| u.index),
                );
            }
            // `PLIRON_UNDEFPHI=1` (opt-in): joins of one value and the
            // lowering's undefined zeros take that value
            // (`pliron_clif_opt::undefphi`).
            if crate::env_is("PLIRON_UNDEFPHI", "1") {
                pliron_clif_opt::undefphi::run(&mut clctx.func, &undef);
            }
            let uen_syms = uen_syms_of(m, &clctx.func);
            let corpus_syms = corpus_syms_of(m, ctx, st, &clctx.func, undef);
            emit(
                idx,
                FnJob {
                    name: n.clone(),
                    id,
                    dbg_slots,
                    dbg_vars: None,
                    align: st.fn_align.get(n.as_str()).copied().unwrap_or(0),
                    func: std::mem::replace(&mut clctx.func, ir::Function::new()),
                    nonnull,
                    vfacts,
                    derived,
                    frozen,
                    noalias,
                    scoped_na,
                    deref,
                    nowrite,
                    call_frozen,
                    nounwind,
                    scoped,
                    invariant,
                    operand_frozen,
                    region_nn,
                    fact_bits: cranelift_codegen::entity::SecondaryMap::new(),
                    block_region,
                    prof,
                    lifetimes,
                    nocap,
                    wclean,
                uen_syms,
                    corpus_syms,
                    sh: shared.clone(),
                    stats: crate::pipeline::Stats::default(),
                    err: None,
                    code: None,
                    dump: crate::env_get("PLIRON_CLIF").is_some_and(|f| n.contains(f)),
                    unopt: st.unopt || st.dead_unopt.contains(n),
                    fcc: None,
                    target_features: f.target_features,
                    copyleaf: None,
                    copyleaf_n: 0,
                },
            );
            m.clear_context(&mut clctx);
        }
        // Pull in the deferred copies the lowered code references; their
        // own bodies can reference more, hence the fixpoint.
        let before = queue.len();
        deferred.retain(|e| {
            let Sym::F(id, _) = ids[e.1.0] else {
                unreachable!()
            };
            let hit = referenced.contains(&id.as_u32());
            if hit {
                queue.push(*e);
            }
            !hit
        });
        if queue.len() == before {
            break;
        }
        }
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "deferdead {name}: {} emit-only copies stubbed, {} referenced and lowered",
                deferred.len(),
                queue.len() - live_n
            );
        }
        for &(idx, (n, f)) in &deferred {
            let Sym::F(id, _) = ids[n] else {
                unreachable!()
            };
            let mut func = ir::Function::with_name_signature(
                ir::UserFuncName::default(),
                make_sig(ctx, f.ty, &f.exts, cc_of(n)),
            );
            let b = func.dfg.make_block();
            func.layout.append_block(b);
            for t in func.signature.params.iter().map(|p| p.value_type).collect::<Vec<_>>() {
                func.dfg.append_block_param(b, t);
            }
            use cranelift_codegen::cursor::Cursor as _;
            let mut pos = cranelift_codegen::cursor::FuncCursor::new(&mut func).at_bottom(b);
            pos.ins().trap(TrapCode::unwrap_user(1));
            emit(idx, FnJob::stub(n.clone(), id, func, shared.clone()));
        }
        pliron_cfg::trace("*pA-lower*", t_lower.as_secs_f64() * 1e3, name);
        pliron_cfg::trace("*pA-fin*", t_fin.as_secs_f64() * 1e3, name);
    };
    // Phase (B): CLIF pipeline + cranelift compile per function. Each job
    // is fully self-contained, so workers can run them in any order;
    // results are applied in declaration order in phase (C), keeping the
    // object byte-identical. Serial when `PLIRON_OPT_BISECT` is set (the
    // bisect counter must number pass applications deterministically) or
    // `PLIRON_PAR=0` overrides. `PLIRON_PAR=N` sizes the shared pool.

    let pending = start_jobs(nthreads, &mut produce);
    drop(produce);
    drop((_sfl, _pgfl));
    pliron_cfg::trace("*phaseA*", tpa.elapsed().as_secs_f64() * 1e3, name);
    // Data initializers, serialized now: they are the last readers of the
    // pliron `Context`. Defined after phase (C), in this order, as before.
    // `_tls_start` must land at the head of .tls — the merged section is
    // input-ordered, so emit it before every other TLS datum.
    let mut gdata = Vec::new();
    {
        let mut globals: Vec<_> = st.globals.iter().collect();
        globals.sort_by_key(|(n, _)| usize::from(n.as_str() != "_tls_start"));
        for (n, g) in globals {
            let Some(init) = g.init else { continue };
            let Some(Sym::D(id, _)) = ids.get(n).copied() else {
                continue;
            };
            let (size, _) = size_align(ctx, init.get_type(ctx));
            let mut bytes = vec![0u8; size as usize];
            let mut relocs = Vec::new();
            write_const(ctx, st, init, 0, &mut bytes, &mut relocs);
            gdata.push((
                n.clone(),
                (g.align, g.mutable, g.used, g.section.clone(), g.linkage),
                id,
                size,
                bytes,
                relocs,
            ));
        }
    }
    if free_ctx {
        if st.dbg.is_some() {
            dbg_consts = Some(dbg_const_pieces(ctx_slot.get(), st));
        }
        let t = std::time::Instant::now();
        ctx_slot.release();
        pliron_cfg::jearena::purge_at(2);
        if crate::env_is("PLIRON_LOWERFREE_STATE", "1") {
            let fnorder = crate::env_get("PLIRON_FNORDER");
            let fnorder_file = crate::env_get("PLIRON_FNORDER_FILE").is_some();
            let keep_prof = fnorder == Some("pgo") || fnorder_file;
            let keep_funcs = fnorder == Some("1") || keep_prof;
            st.shed_after_phase_a(keep_funcs, keep_prof);
        }
        pliron_cfg::trace("*lowerfree*", t.elapsed().as_secs_f64() * 1e3, name);
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "lowerfree {name}: pliron Context released after phase (A)");
        }
    }
    let mut jobs = finish_jobs(pending, name, None);
    if fastcc {
        // `PLIRON_MEMFAST_LEAF`: compile the leaf copy helper first and
        // hand its written-register set to every caller.
        // `PLIRON_MEMFAST_LEAF_MIN` (default 2): sites the CGU must have
        // for the helper's body to pay for itself.
        let mut seed = Vec::new();
        let sites: u32 = jobs.iter().map(|j| j.copyleaf_n).sum();
        let min = crate::env_get("PLIRON_MEMFAST_LEAF_MIN").and_then(|v| v.parse().ok()).unwrap_or(2u32);
        if sites > 0 && sites >= min {
            let pt = cfg.pointer_type();
            let mut sig = Signature::new(cc);
            for _ in 0..3 {
                sig.params.push(AbiParam::new(pt));
            }
            let fid = m.declare_function("__pliron_copy_leaf", Linkage::Local, &sig).unwrap();
            cranelift_codegen::pliron_fastcc_begin(std::iter::empty());
            copy_leaf_helper(&mut *m, fid, &mut clctx, &mut fbc, cc, cfg, st.notrap, true);
            if let Some(w) = cranelift_codegen::pliron_fastcc_end() {
                seed.push((fid.as_u32(), w));
            }
            for j in jobs.iter_mut().filter(|j| j.copyleaf_n > 0) {
                j.copyleaf = Some(fid);
            }
        }
        jobs = fastcc_compile(jobs, &fastcc_ok, &seed, name, nthreads);
    }
    let jobs = jobs;
    let tpc = std::time::Instant::now();
    // Phase (C): apply compiled code to the object in the original
    // function order — identical to what `define_function` did after
    // compiling each function serially.
    let _spc = tracing::info_span!(target: "pliron::phase", "phasec").entered();
    let _pgpc = hprof.activity("pliron_phasec", None);
    // x64 without SSSE3 lowers `shuffle`/`swizzle.i8x16` to an `X86Pshufb`
    // libcall; note any compiled function that references it so phase (C+)
    // can define the helper (nothing in the Rust runtime provides it).
    let mut needs_pshufb = false;
    let mut dbg_fns = Vec::new();
    // `PLIRON_FNORDER=1` (opt-in): emit functions with a loop first and
    // `#[cold]` ones last, each group in declaration order, so the hot
    // code of a CGU sits together in the text section (ld64 and the ELF
    // linkers keep an object's function order). Placement otherwise
    // follows declaration order, which mixes hot loops with cold paths.
    // `PLIRON_FNORDER=pgo` (opt-in): same idea with measured hotness —
    // functions sort by descending profiled entry count (BOLT's
    // reordering, at the granularity codegen controls).
    let mut emit: Vec<usize> = (0..jobs.len()).collect();
    match crate::env_get("PLIRON_FNORDER") {
        Some("pgo") => {
            let keys: Vec<_> = jobs
                .iter()
                .map(|j| crate::pgo::fnorder_key(st, j.name.as_str()))
                .collect();
            emit.sort_by_key(|&i| keys[i]);
        }
        Some("1") => {
            let class = |j: &FnJob| -> u8 {
                if st.funcs.get(j.name.as_str()).is_some_and(|f| f.cold) {
                    2
                } else if has_back_edge(&j.func) {
                    0
                } else {
                    1
                }
            };
            let keys: Vec<u8> = jobs.iter().map(class).collect();
            emit.sort_by_key(|&i| keys[i]);
        }
        _ => {}
    }
    // `PLIRON_FNORDER_FILE=<path>`: append `sym<TAB>entry_count` for
    // each emitted function. `pliron-prof fnorder` merges the files
    // from every object into a linker order file (`ld64 -order_file`,
    // `lld --symbol-ordering-file`) — whole-binary hot-first layout,
    // which per-object ordering alone can't reach.
    if let Some(path) = crate::env_get("PLIRON_FNORDER_FILE") {
        use std::io::Write;
        let mut buf = String::new();
        for &i in &emit {
            let j = &jobs[i];
            let (_, std::cmp::Reverse(c)) = crate::pgo::fnorder_key(st, j.name.as_str());
            buf.push_str(&j.name);
            buf.push('\t');
            buf.push_str(&c.to_string());
            buf.push('\n');
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(path) {
            let _ = f.write_all(buf.as_bytes());
        }
    }
    // `PLIRON_MERGEFN` (default on, `=0` off): LLVM's `MergeFunctions` at emission
    // (`merge_plan`): a function whose body equals another's of this CGU
    // becomes a second symbol on that body. rustc declares every function
    // `unnamed_addr` ("function addresses in Rust are never significant",
    // rustc_codegen_llvm `declare.rs`) and runs the LLVM pass with
    // `-mergefunc-use-aliases` (`-Zmerge-functions`, target default
    // `aliases`, at opt-levels 2, 3, s and z: `State::merge_fns`), which
    // aliases address-taken and exported functions alike, so this is no
    // weaker than stock. ELF and Mach-O only, and not with hot-reload thunks
    // (one per function). The alias keeps no DWARF subprogram and no FDE of
    // its own: its address range is the target's, as with LLVM's alias.
    let merged: FxHashMap<FuncId, FuncId> = if st.merge_fns
        && !hot
        && crate::env_is("PLIRON_MERGEFN", "1")
        && matches!(
            isa.triple().binary_format,
            target_lexicon::BinaryFormat::Macho | target_lexicon::BinaryFormat::Elf
        ) {
        merge_plan(&jobs, &emit, &*m)
    } else {
        FxHashMap::default()
    };
    let mut aliases: Vec<(FuncId, FuncId)> = Vec::new();
    for j in emit.iter().map(|&i| &jobs[i]) {
        stats.merge(&j.stats);
        let Some(code) = &j.code else {
            let n = &j.name;
            // Known capacity limits are a backend limitation, not a bug:
            // report cleanly instead of dumping a multi-MB function into
            // an ICE.
            if let Some(
                e @ (cranelift_codegen::CodegenError::ImplLimitExceeded
                | cranelift_codegen::CodegenError::CodeTooLarge),
            ) = &j.err
            {
                host.fatal(format!("function `{n}` too large: {e}"));
            }
            panic!(
                "cranelift rejected `{n}`: {:?}\n{}",
                j.err,
                j.func.display()
            );
        };
        if let Some(v) = &code.vcode {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::dump", "==== vcode {} ====\n{v}", j.name)
            };
            if let Some(d) = crate::env_get("PLIRON_CODEBIN") {
                let _ = std::fs::write(format!("{d}/{}.bin", j.name), code.buffer.data());
            }
        }
        let relocs: Vec<cranelift_module::ModuleReloc> = code
            .buffer
            .relocs()
            .iter()
            .map(|r| {
                let mr = cranelift_module::ModuleReloc::from_mach_reloc(r, &j.func, j.id);
                needs_pshufb |= matches!(
                    mr.name,
                    cranelift_module::ModuleRelocTarget::LibCall(ir::LibCall::X86Pshufb)
                );
                mr
            })
            .collect();
        let align = u64::from(code.buffer.min_alignment).max(j.align);
        if let Some(&target) = merged.get(&j.id) {
            aliases.push((j.id, target));
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::mergefn", "alias {} = {}", j.name, m.declarations().get_function_decl(target).linkage_name(target));
            }
            continue;
        }
        // `PLIRON_X64_CONSTRO`: the object module places the constants.
        let consts = !code.buffer.const_refs().is_empty();
        if consts {
            cranelift_object::pliron_stash_consts(Some((
                code.buffer.const_refs().to_vec(),
                code.buffer.const_pool().to_vec(),
            )));
        }
        m.define_function_bytes(j.id, align, code.buffer.data(), &relocs)
            .unwrap_or_else(|e| panic!("define {}: {e}", j.name));
        if consts {
            cranelift_object::pliron_stash_consts(None);
        }
        if st.dbg.is_some() {
            dbg_fns.push(crate::dwarf::FnLines {
                id: j.id,
                sym: j.name.clone(),
                size: code.buffer.data().len() as u32,
                ranges: code
                    .buffer
                    .get_srclocs_sorted()
                    .iter()
                    .filter(|r| !r.loc.as_abs().is_default())
                    .map(|r| (r.start, r.end, r.loc.as_abs().bits()))
                    .collect(),
                vars: j.dbg_vars.clone().unwrap_or_else(|| dbg_slot_vars(&j.func, code)),
                labels: dbg_label_ranges(&**isa, code),
            });
        }
        eh.add_function(m, j.id, code);
    }

    if !tpde_compiled.is_empty() || (tpde_on && crate::env_is("PLIRON_TPDE_STATS", "1")) {
        let hits = tpde_compiled.len();
        let tot = hits + tpde_miss;
        if crate::env_is("PLIRON_TPDE_STATS", "1") {
            let pct = if tot > 0 { hits * 100 / tot } else { 0 };
            let mut rs: Vec<_> = tpde_reasons.iter().collect();
            rs.sort_by_key(|&(_, c)| std::cmp::Reverse(*c));
            let top: Vec<String> = rs.iter().take(6).map(|(k, v)| format!("{k}={v}")).collect();
            eprintln!("tpde {name}: {hits}/{tot} fns ({pct}%) miss: {}", top.join(" "));
        }
        for (id, align, n, comp) in tpde_compiled {
            let len = comp.bytes.len() as u32;
            m.define_function_bytes(id, align.max(16), &comp.bytes, &comp.relocs)
                .unwrap_or_else(|e| panic!("tpde define {n}: {e}"));
            if st.dbg.is_some() {
                dbg_fns.push(crate::dwarf::FnLines {
                    id,
                    sym: n,
                    size: len,
                    ranges: comp.dbg_ranges,
                    vars: comp.dbg_vars,
                    labels: Vec::new(),
                });
            }
            eh.add_raw_sysv_fp_function(m, id, len, &comp.call_sites);
        }
    }

    if needs_pshufb {
        x86_pshufb_helper(&mut *m, &mut clctx, &mut fbc, cc, cfg);
    }
    for (idx, fid) in scratch.small_copy_fids.into_iter().enumerate() {
        if let Some(fid) = fid {
            small_copy_helper(
                &mut *m,
                fid,
                idx == 1,
                &mut clctx,
                &mut fbc,
                cc,
                cfg,
                st.notrap,
                true,
            );
        }
    }

    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::timing", tracing::Level::INFO)
    {
        let mut t: Vec<_> = stats.timing.iter().collect();
        t.sort_by_key(|(_, d)| std::cmp::Reverse(**d));
        for (n, d) in t {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::timing", "timing {name} {n} {:.3}ms", d.as_secs_f64() * 1e3)
            };
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "pipeline {name}: {}", crate::config::config().describe())
        };
    }
    if st.loadfwd
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        let (forwarded, peeped, slot_dse) = (stats.forwarded, stats.peeped, stats.slot_dse);
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "loadfwd {name}: {forwarded} loads forwarded, {peeped} peepholes, {slot_dse} dead slot stores"
            )
        };
    }
    if st.jumpthread
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        let (threaded, dead_params, dominated_folds, merged, unreached, dupd) = (
            stats.threaded,
            stats.dead_params,
            stats.dominated_folds,
            stats.merged,
            stats.unreached,
            stats.dupd,
        );
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "jumpthread {name}: {threaded} edges threaded, {dead_params} dead params removed, {dominated_folds} dominated conditions folded, {merged} exit blocks merged, {unreached} unreachable edges, {dupd} returns duplicated"
            )
        };
    }
    // (name, bytes, align, relocs, writable, used, section name, linkage)
    let mut custom_secs: Vec<CustomSec> = Vec::new();
    for (n, (g_align, g_mutable, g_used, g_section, g_linkage), id, size, bytes, relocs) in gdata {
        if macho && g_section.is_some() {
            // cranelift-object calls add_section per data object, and it never
            // merges same-named sections, so N linkme/#[link_section] statics
            // would produce N sections and overflow Mach-O's u8 n_sect field.
            // Emit them into shared sections ourselves after finish().
            custom_secs.push((
                n.clone(),
                bytes,
                g_align.max(1),
                relocs,
                g_mutable,
                g_used,
                g_section.clone().unwrap(),
                g_linkage,
            ));
            continue;
        }
        let mut desc = DataDescription::new();
        desc.define(bytes.into_boxed_slice());
        // LLVM places constants in 16-byte-capped mergeable/aligned sections;
        // crates that reinterpret `&[u8]` statics rely on that by accident.
        // r[impl front.const.align]
        let mut align = g_align.max(1);
        if !g_mutable && g_section.is_none() {
            let pref = if size > 16 {
                16
            } else if size.is_power_of_two() {
                size
            } else {
                1
            };
            align = align.max(pref);
        }
        desc.set_align(align);
        if g_used {
            desc.set_used(true);
        }
        if let Some(sec) = &g_section {
            desc.set_custom_section(sec);
        }
        for (off, sym, addend) in relocs {
            match ids.get(&sym).copied() {
                Some(Sym::F(fid, _)) => {
                    let fr = m.declare_func_in_data(fid, &mut desc);
                    desc.write_function_addr(off as u32, fr);
                }
                Some(Sym::D(did, _)) => {
                    let gv = m.declare_data_in_data(did, &mut desc);
                    desc.write_data_addr(off as u32, gv, addend);
                }
                None => panic!("unknown symbol {sym} in initializer of {n}"),
            }
        }
        m.define_data(id, &desc)
            .unwrap_or_else(|e| panic!("define data {n}: {e}"));
    }
    pliron_cfg::trace("*phaseC*", tpc.elapsed().as_secs_f64() * 1e3, name);
    let mut va_list: Vec<String> = va_tramps_pop().into_iter().collect();
    va_list.sort();
    let va_asm: String = va_list.concat();
    Lowered {
        eh,
        ids,
        verbatim_syms,
        custom_secs,
        hot_asm: crate::hot::thunks_wrap(
            &hot_asm,
            macho,
            isa.triple().architecture == target_lexicon::Architecture::X86_64,
        ),
        va_asm,
        dbg_fns,
        dbg_consts,
        aliases,
    }
}

/// `-g`: (decl group, offset from FP) of each variable-holding stack slot
/// (see the `AllocaOp` lowering) the final code still addresses. A slot
/// slotmerge folded away keeps its frame space but not its contents.
fn dbg_slot_vars(func: &ir::Function, code: &cranelift_codegen::CompiledCode) -> Vec<(u32, i64)> {
    let Some(fl) = code.buffer.frame_layout() else {
        return Vec::new();
    };
    let keyed: Vec<_> = func
        .sized_stack_slots
        .iter()
        .filter_map(|(ss, d)| Some((ss, d.key?.bits())))
        .collect();
    if keyed.is_empty() {
        return Vec::new();
    }
    let mut used = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let Some(ss) = func.dfg.insts[i].stack_slot() {
                used.insert(ss);
            }
        }
    }
    keyed
        .into_iter()
        .filter(|(ss, _)| used.contains(ss))
        .map(|(ss, k)| {
            let off = fl.stackslots[ss].offset as i64 - fl.frame_to_fp_offset as i64;
            (k as u32 - 1, off)
        })
        .collect()
}

/// `-g`: variable pieces held by constants (`State::consts` values carrying
/// `Context::dbg_notes`): piece id → bits. Constants have no code, so they
/// get no value label; a piece only constants hold reads as that constant
/// over its whole function (the DWARF writer drops it when some value
/// computed at run time holds it too). Pieces two constants disagree on
/// are left out.
fn dbg_const_pieces(ctx: &Context, st: &State) -> FxHashMap<u32, u64> {
    let mut out: FxHashMap<u32, Option<u64>> = FxHashMap::default();
    for (v, ids) in ctx.dbg_notes.borrow().iter() {
        let bits = match st.consts.get(*v) {
            Some(ConstVal::Bits(b)) if *b <= u64::MAX as u128 => *b as u64,
            Some(ConstVal::Zero) => 0,
            _ => continue,
        };
        for &id in ids {
            let e = out.entry(id).or_insert(Some(bits));
            if *e != Some(bits) {
                *e = None;
            }
        }
    }
    out.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

/// `-g`: each value label's machine-code ranges, registers as DWARF numbers.
fn dbg_label_ranges(
    isa: &dyn TargetIsa,
    code: &cranelift_codegen::CompiledCode,
) -> Vec<(u32, Vec<(u32, u32, crate::dwarf::ValLoc)>)> {
    use cranelift_codegen::LabelValueLoc;
    let mut out: Vec<_> = code
        .value_labels_ranges
        .iter()
        .map(|(l, rs)| {
            let rs = rs
                .iter()
                .filter_map(|r| {
                    let loc = match r.loc {
                        LabelValueLoc::Reg(reg) => crate::dwarf::ValLoc::Reg(isa.map_regalloc_reg_to_dwarf(reg).ok()?),
                        LabelValueLoc::CFAOffset(o) => crate::dwarf::ValLoc::Cfa(o),
                    };
                    (r.start < r.end).then_some((r.start, r.end, loc))
                })
                .collect();
            (l.as_u32(), rs)
        })
        .collect();
    out.sort_by_key(|x| x.0);
    out
}

/// `-g`: the next instructions belong to location `l` (a `State::dbg` id).
/// A CLIF function keeps its srclocs as offsets from a base, the first one
/// set unless the base was given (`RelSourceLoc`), and the offset
/// `0x7fff_ffff` means "none": with the default base, an instruction whose
/// id was one less than the function's first lost its location (and its
/// line row: `<Utf8Error as Debug>::fmt`'s call). Base 0 makes every
/// offset the id itself.
fn set_dbg_srcloc(b: &mut FunctionBuilder<'_>, l: u32) {
    b.func.params.ensure_base_srcloc(ir::SourceLoc::new(0));
    b.set_srcloc(ir::SourceLoc::new(l));
}

/// `-g`: a constant takes the source location of its first user. Lowering
/// shares one per block and passes hoist and dedupe them, so a constant's
/// own srcloc is that of whichever statement created it first; wherever
/// its `mov` lands it would start a row for that statement — at O0,
/// `next` then stopped on a line already passed. (Clearing it instead
/// loses statements whose only code is a constant, like `return Ok(())`.)
fn dbg_const_srclocs(func: &mut ir::Function) {
    use cranelift_codegen::ir::{BlockArg, Opcode};
    let is_const = |func: &ir::Function, i: ir::Inst| {
        matches!(
            func.dfg.insts[i].opcode(),
            Opcode::Iconst | Opcode::F16const | Opcode::F32const | Opcode::F64const | Opcode::F128const | Opcode::Vconst
        )
    };
    let mut done: FxHashSet<ir::Inst> = FxHashSet::default();
    let mut set: Vec<(ir::Inst, ir::SourceLoc)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let loc = func.srcloc(i);
            if loc.is_default() || is_const(func, i) {
                continue;
            }
            let dfg = &func.dfg;
            let mut args: Vec<ir::Value> = dfg.inst_args(i).to_vec();
            for bc in dfg.insts[i].branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
                args.extend(bc.args(&dfg.value_lists).filter_map(|a| match a {
                    BlockArg::Value(v) => Some(v),
                    _ => None,
                }));
            }
            for a in args {
                let a = dfg.resolve_aliases(a);
                if let ir::ValueDef::Result(d, _) = dfg.value_def(a)
                    && is_const(func, d)
                    && done.insert(d)
                {
                    set.push((d, loc));
                }
            }
        }
    }
    for (i, l) in set {
        func.set_srcloc(i, l);
    }
}

/// `-g`: a block param every incoming value of which carries label `L`
/// holds that variable piece too (a merge of its assignments — what
/// LLVM's mem2reg marks on the phis it inserts). Lowering labels only the
/// values stores wrote, so without this a loop-carried variable has no
/// location inside the loop. Iterated (a param fed by another param) to a
/// fixpoint, at most 8 rounds; it only adds labels, never touches code.
fn dbg_phi_labels(func: &mut ir::Function) {
    use cranelift_codegen::ir::BlockArg;
    let dfg = &func.dfg;
    let Some(vl) = dfg.values_labels.as_ref() else {
        return;
    };
    // Labels by resolved value (an alias's labels are its original's).
    let mut labs: FxHashMap<ir::Value, Vec<ir::ValueLabel>> = FxHashMap::default();
    for (&v, a) in vl {
        if let ir::ValueLabelAssignments::Starts(st) = a {
            let r = dfg.resolve_aliases(v);
            labs.entry(r).or_default().extend(st.iter().map(|s| s.label));
        }
    }
    if labs.is_empty() {
        return;
    }
    // Incoming values per block param; `None` once one isn't a plain value.
    let mut inc: FxHashMap<(ir::Block, usize), Option<Vec<ir::Value>>> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else { continue };
        for bc in dfg.insts[t].branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
            let dest = bc.block(&dfg.value_lists);
            for (k, a) in bc.args(&dfg.value_lists).enumerate() {
                let e = inc.entry((dest, k)).or_insert_with(|| Some(Vec::new()));
                match (e.as_mut(), a) {
                    (Some(vs), BlockArg::Value(v)) => vs.push(dfg.resolve_aliases(v)),
                    _ => *e = None,
                }
            }
        }
    }
    let mut keys: Vec<(ir::Block, usize)> = inc.keys().copied().collect();
    keys.sort_unstable();
    let mut added: Vec<(ir::Value, ir::ValueLabel)> = Vec::new();
    for _ in 0..8 {
        let mut changed = false;
        for &(b, k) in &keys {
            let Some(Some(vs)) = inc.get(&(b, k)) else { continue };
            let Some(&p) = dfg.block_params(b).get(k) else { continue };
            let mut common: Option<Vec<ir::ValueLabel>> = None;
            for &v in vs.iter().filter(|&&v| v != p) {
                let l = labs.get(&v).map_or(&[][..], |l| &l[..]);
                common = Some(match common {
                    None => l.to_vec(),
                    Some(c) => c.into_iter().filter(|x| l.contains(x)).collect(),
                });
            }
            let Some(common) = common else { continue };
            let have = labs.entry(p).or_default();
            for l in common {
                if !have.contains(&l) {
                    have.push(l);
                    added.push((p, l));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let added: Vec<(ir::Value, u32)> = added.into_iter().map(|(v, l)| (v, l.as_u32())).collect();
    dbg_label(&mut func.dfg, &added);
}

/// Attach value labels `(value, label)` (see `FnLower::dbg_value_labels`).
fn dbg_label(dfg: &mut ir::DataFlowGraph, labels: &[(ir::Value, u32)]) {
    pliron_clif_opt::dbglabel::add(dfg, labels)
}

/// Define `__cranelift_x86_pshufb` in `m` as a private function.
///
/// On x64 without SSSE3 the ISLE `lower_pshufb` helper (used by `shuffle`
/// and `swizzle.i8x16`) emits a call to the `X86Pshufb` libcall, which
/// `default_libcall_names` names `__cranelift_x86_pshufb`. No Rust runtime
/// supplies that symbol — upstream embedders (wasmtime) provide it
/// themselves — so the object would carry an unresolvable import. A local
/// definition satisfies it instead: `ObjectModule`'s reloc resolution looks
/// libcall names up in the object's own symbol table before inventing an
/// import.
///
/// pshufb semantics are `r[i] = (m[i] & 0x80) ? 0 : a[m[i] & 15]`: a byte
/// gather with a high-bit kill. Nothing below SSSE3 gathers by byte index,
/// so the body spills both vectors to stack slots and selects each result
/// byte with scalar loads/stores — correct on every ISA.
fn x86_pshufb_helper(
    m: &mut dyn Module,
    clctx: &mut cranelift_codegen::Context,
    fbc: &mut FunctionBuilderContext,
    cc: CallConv,
    tcfg: TargetFrontendConfig,
) {
    let isa = m.isa();
    let pt = isa.pointer_type();
    let sig = ir::LibCall::X86Pshufb.signature(CallConv::for_libcall(isa.flags(), cc), pt);
    let fid = m
        .declare_function("__cranelift_x86_pshufb", Linkage::Local, &sig)
        .unwrap();
    let mut func =
        ir::Function::with_name_signature(ir::UserFuncName::user(0, fid.index() as u32), sig);
    {
        let mut b = FunctionBuilder::new(&mut func, fbc);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        b.seal_block(block);
        let a = b.block_params(block)[0];
        let mask = b.block_params(block)[1];
        let flags = MemFlagsData::trusted();
        let mk_slot = |b: &mut FunctionBuilder<'_>| {
            let ss =
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
            b.ins().stack_addr(pt, ss, 0)
        };
        let pa = mk_slot(&mut b);
        let pm = mk_slot(&mut b);
        let pr = mk_slot(&mut b);
        b.ins().store(flags, a, pa, 0);
        b.ins().store(flags, mask, pm, 0);
        let zero = b.ins().iconst(clt::I32, 0);
        for i in 0..16i32 {
            let mb = b.ins().uload8(clt::I32, flags, pm, i);
            let idx = b.ins().band_imm_u(mb, 0x0f);
            let idxp = if pt == clt::I64 {
                b.ins().uextend(clt::I64, idx)
            } else {
                idx
            };
            let p = b.ins().iadd(pa, idxp);
            let byte = b.ins().uload8(clt::I32, flags, p, 0);
            let hi = b.ins().band_imm_u(mb, 0x80);
            let kill = b.ins().icmp_imm_u(IntCC::NotEqual, hi, 0);
            let byte = b.ins().select(kill, zero, byte);
            b.ins().istore8(flags, byte, pr, i);
        }
        let r = b.ins().load(clt::I8X16, flags, pr, 0);
        b.ins().return_(&[r]);
        b.finalize(tcfg);
    }
    clctx.func = func;
    m.define_function(fid, clctx)
        .unwrap_or_else(|e| panic!("define __cranelift_x86_pshufb: {e}"));
    m.clear_context(clctx);
}

/// Define `__pliron_copy_leaf(dst, src, n)` (`PLIRON_MEMFAST_LEAF`): copies
/// `n <= 2k` bytes (`k = 16` with SIMD, `8` otherwise; the caller sends
/// larger sizes to libc) and returns nothing. Every tier loads before it
/// stores, so the one body serves `memcpy` and `memmove`. No call, no
/// stack: the compiled body has no frame, and FASTCC gives its callers a
/// clobber set of only the registers it writes.
#[allow(clippy::too_many_arguments)]
fn copy_leaf_helper(
    m: &mut dyn Module,
    fid: FuncId,
    clctx: &mut cranelift_codegen::Context,
    fbc: &mut FunctionBuilderContext,
    cc: CallConv,
    tcfg: TargetFrontendConfig,
    notrap: bool,
    vec128: bool,
) {
    let pt = tcfg.pointer_type();
    let mut sig = Signature::new(cc);
    sig.params.push(AbiParam::new(pt));
    sig.params.push(AbiParam::new(pt));
    sig.params.push(AbiParam::new(pt));
    let t = if crate::pass_enabled("PLIRON_SIMD") && vec128 { clt::I8X16 } else { clt::I64 };
    let k = t.bytes() as i64;
    let f = if notrap { MemFlagsData::new().with_notrap() } else { MemFlagsData::new() };
    let mut func =
        ir::Function::with_name_signature(ir::UserFuncName::user(0, fid.index() as u32), sig);
    {
        let mut b = FunctionBuilder::new(&mut func, fbc);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let dst = b.block_params(entry)[0];
        let src = b.block_params(entry)[1];
        let n = b.block_params(entry)[2];
        let src_end = b.ins().iadd(src, n);
        let dst_end = b.ins().iadd(dst, n);
        let mut widths: Vec<(i64, ir::Type)> = vec![(k, t)];
        if k == 16 {
            widths.push((8, clt::I64));
        }
        widths.push((4, clt::I32));
        for (w, wt) in widths {
            let (hit, miss) = (b.create_block(), b.create_block());
            let ge = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, w);
            b.ins().brif(ge, hit, &[], miss, &[]);
            b.switch_to_block(hit);
            let v0 = b.ins().load(wt, f, src, 0);
            let v1 = b.ins().load(wt, f, src_end, -(w as i32));
            b.ins().store(f, v0, dst, 0);
            b.ins().store(f, v1, dst_end, -(w as i32));
            b.ins().return_(&[]);
            b.switch_to_block(miss);
        }
        let (some, zero) = (b.create_block(), b.create_block());
        b.ins().brif(n, some, &[], zero, &[]);
        b.switch_to_block(some);
        let half = b.ins().ushr_imm_u(n, 1);
        let sm = b.ins().iadd(src, half);
        let dm = b.ins().iadd(dst, half);
        let b0 = b.ins().load(clt::I8, f, src, 0);
        let b1 = b.ins().load(clt::I8, f, sm, 0);
        let b2 = b.ins().load(clt::I8, f, src_end, -1);
        b.ins().store(f, b0, dst, 0);
        b.ins().store(f, b1, dm, 0);
        b.ins().store(f, b2, dst_end, -1);
        b.ins().return_(&[]);
        b.switch_to_block(zero);
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(tcfg);
    }
    clctx.func = func;
    m.define_function(fid, clctx).unwrap_or_else(|e| panic!("define __pliron_copy_leaf: {e}"));
    m.clear_context(clctx);
}

/// Define `__pliron_small_memcpy` / `__pliron_small_memmove` as a private
/// per-CGU leaf-fast-path helper (`PLIRON_MEMFAST_OUTLINE`).
///
/// Handles `0..=2k` bytes (`k = 16` with SIMD, `8` otherwise) with two
/// overlapping loads before stores (valid for both `memcpy` and overlapping
/// `memmove`), using `src_end = src + n` / `dst_end = dst + n` negative
/// displacements so every tier skips recomputing `n - w` and pointer adds.
/// Sizes `> 2k` call libc `memcpy`/`memmove` from a cold block.
#[allow(clippy::too_many_arguments)]
fn small_copy_helper(
    m: &mut dyn Module,
    fid: FuncId,
    memcpy: bool,
    clctx: &mut cranelift_codegen::Context,
    fbc: &mut FunctionBuilderContext,
    cc: CallConv,
    tcfg: TargetFrontendConfig,
    notrap: bool,
    vec128: bool,
) {
    let pt = tcfg.pointer_type();
    let mut sig = Signature::new(cc);
    sig.params.push(AbiParam::new(pt));
    sig.params.push(AbiParam::new(pt));
    sig.params.push(AbiParam::new(pt));
    sig.returns.push(AbiParam::new(pt));
    let t = if crate::pass_enabled("PLIRON_SIMD") && vec128 {
        clt::I8X16
    } else {
        clt::I64
    };
    let k = t.bytes() as i64;
    let f = if notrap {
        MemFlagsData::new().with_notrap()
    } else {
        MemFlagsData::new()
    };
    let mut func =
        ir::Function::with_name_signature(ir::UserFuncName::user(0, fid.index() as u32), sig);
    {
        let mut b = FunctionBuilder::new(&mut func, fbc);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let dst = b.block_params(entry)[0];
        let src = b.block_params(entry)[1];
        let n = b.block_params(entry)[2];

        let le = b.create_block();
        let big = b.create_block();
        b.set_cold_block(big);
        let gt = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, 2 * k);
        b.ins().brif(gt, big, &[], le, &[]);

        b.switch_to_block(le);
        let src_end = b.ins().iadd(src, n);
        let dst_end = b.ins().iadd(dst, n);

        let fast = b.create_block();
        let below_k = b.create_block();
        let ge_k = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, k);
        b.ins().brif(ge_k, fast, &[], below_k, &[]);

        b.switch_to_block(fast);
        let v0 = b.ins().load(t, f, src, 0);
        let v1 = b.ins().load(t, f, src_end, -(k as i32));
        b.ins().store(f, v0, dst, 0);
        b.ins().store(f, v1, dst_end, -(k as i32));
        b.ins().return_(&[dst]);

        b.switch_to_block(below_k);
        let mut widths: Vec<(i64, ir::Type)> = Vec::new();
        if k == 16 {
            widths.push((8, clt::I64));
        }
        widths.push((4, clt::I32));
        for (w, wt) in widths {
            let hit = b.create_block();
            let miss = b.create_block();
            let ge = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, w);
            b.ins().brif(ge, hit, &[], miss, &[]);
            b.switch_to_block(hit);
            let v0 = b.ins().load(wt, f, src, 0);
            let v1 = b.ins().load(wt, f, src_end, -(w as i32));
            b.ins().store(f, v0, dst, 0);
            b.ins().store(f, v1, dst_end, -(w as i32));
            b.ins().return_(&[dst]);
            b.switch_to_block(miss);
        }

        let some = b.create_block();
        let zero = b.create_block();
        b.ins().brif(n, some, &[], zero, &[]);

        b.switch_to_block(some);
        let half = b.ins().ushr_imm_u(n, 1);
        let sm = b.ins().iadd(src, half);
        let dm = b.ins().iadd(dst, half);
        let b0 = b.ins().load(clt::I8, f, src, 0);
        let b1 = b.ins().load(clt::I8, f, sm, 0);
        let b2 = b.ins().load(clt::I8, f, src_end, -1);
        b.ins().store(f, b0, dst, 0);
        b.ins().store(f, b1, dm, 0);
        b.ins().store(f, b2, dst_end, -1);
        b.ins().return_(&[dst]);

        b.switch_to_block(zero);
        b.ins().return_(&[dst]);

        b.switch_to_block(big);
        let mut msig = Signature::new(tcfg.default_call_conv);
        msig.params.push(AbiParam::new(pt));
        msig.params.push(AbiParam::new(pt));
        msig.params.push(AbiParam::new(pt));
        msig.returns.push(AbiParam::new(pt));
        let msig_ref = b.import_signature(msig);
        let mf = b.import_function(ir::ExtFuncData {
            name: ir::ExternalName::LibCall(if memcpy {
                ir::LibCall::Memcpy
            } else {
                ir::LibCall::Memmove
            }),
            signature: msig_ref,
            colocated: false,
            patchable: false,
        });
        let ci = b.ins().call(mf, &[dst, src, n]);
        let rv = b.inst_results(ci)[0];
        b.ins().return_(&[rv]);

        b.seal_all_blocks();
        b.finalize(tcfg);
    }
    clctx.func = func;
    let nm = if memcpy {
        "__pliron_small_memcpy"
    } else {
        "__pliron_small_memmove"
    };
    m.define_function(fid, clctx)
        .unwrap_or_else(|e| panic!("define {nm}: {e}"));
    m.clear_context(clctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::settings::{self, Configurable};

    /// A function that calls `LibCall::X86Pshufb` (like x64's `lower_pshufb`
    /// emits) must not leave the object with an undefined
    /// `__cranelift_x86_pshufb` import once the helper is defined: the
    /// libcall's symbol-name lookup reuses the local definition. Runnable
    /// on any host — the call only needs a symbol reloc, not x86 codegen.
    /// An instruction whose location id is one less than the function's
    /// first kept no srcloc with the default base: `(820 - 821) & 0x7fff_ffff`
    /// is the "none" offset.
    #[test]
    fn dbg_srcloc_one_below_the_first_is_kept() {
        let mut f = ir::Function::new();
        let mut fbc = FunctionBuilderContext::new();
        let (i1, i2, i3) = {
            let mut b = FunctionBuilder::new(&mut f, &mut fbc);
            let block = b.create_block();
            b.switch_to_block(block);
            b.seal_block(block);
            set_dbg_srcloc(&mut b, 821);
            let v = b.ins().iconst(clt::I64, 1);
            let i1 = b.func.dfg.value_def(v).unwrap_inst();
            set_dbg_srcloc(&mut b, 820);
            let w = b.ins().iadd(v, v);
            let i2 = b.func.dfg.value_def(w).unwrap_inst();
            set_dbg_srcloc(&mut b, 1);
            let x = b.ins().iadd(w, v);
            let i3 = b.func.dfg.value_def(x).unwrap_inst();
            b.ins().return_(&[]);
            (i1, i2, i3)
        };
        assert_eq!(f.srcloc(i1), ir::SourceLoc::new(821));
        assert_eq!(f.srcloc(i2), ir::SourceLoc::new(820));
        assert_eq!(f.srcloc(i3), ir::SourceLoc::new(1));
    }

    /// `PLIRON_X64_CONSTRO`: a function's constants leave its code for
    /// `.rodata`, so two functions that differ only in a constant have equal
    /// code bytes (the RIP-relative field is patched at object emission).
    /// MERGEFN's key must read the constants, or `x * 2.5` would become an
    /// alias of `x * 3.5`. Needs the x86 backend: runs on an x86-64 host.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn merge_key_reads_rodata_constants() {
        let isa = {
            let mut fb = settings::builder();
            fb.set("opt_level", "speed").unwrap();
            cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu")
                .unwrap()
                .finish(settings::Flags::new(fb))
                .unwrap()
        };
        let compile = |c: f64| {
            let mut sig = Signature::new(CallConv::SystemV);
            sig.params.push(AbiParam::new(clt::F64));
            sig.returns.push(AbiParam::new(clt::F64));
            let mut f = ir::Function::with_name_signature(ir::UserFuncName::user(0, 0), sig);
            let mut fbc = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut f, &mut fbc);
                let block = b.create_block();
                b.append_block_params_for_function_params(block);
                b.switch_to_block(block);
                b.seal_block(block);
                let x = b.block_params(block)[0];
                let k = b.ins().f64const(Ieee64::with_float(c));
                let y = b.ins().fmul(x, k);
                b.ins().return_(&[y]);
            }
            let mut ctx = cranelift_codegen::Context::for_function(f);
            ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
            let code = ctx.compiled_code().unwrap();
            (
                code.buffer.data().to_vec(),
                code.buffer.const_refs().len(),
                merge_key(code, &[], 16, FuncId::from_u32(0), &FxHashMap::default()),
            )
        };
        cranelift_codegen::pliron_set_consts_out(true);
        let (da, na, ka) = compile(2.5);
        let (db, nb, kb) = compile(3.5);
        cranelift_codegen::pliron_set_consts_out(false);
        assert_eq!((na, nb), (1, 1), "the constant goes to .rodata");
        assert_eq!(da, db, "code bytes no longer hold the constant");
        assert_ne!(ka, kb, "merge key must tell the constants apart");
    }

    #[test]
    fn pshufb_helper_satisfies_libcall_import() {
        let mut fb = settings::builder();
        fb.set("is_pic", "true").unwrap();
        fb.set(
            "enable_verifier",
            if cfg!(debug_assertions) {
                "true"
            } else {
                "false"
            },
        )
        .unwrap();
        let flags = settings::Flags::new(fb);
        let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
            .unwrap()
            .finish(flags)
            .unwrap();
        let b = ObjectBuilder::new(isa.clone(), "t".to_string(), default_libcall_names()).unwrap();
        let mut m = ObjectModule::new(b);
        let cc = isa.default_call_conv();
        let cfg = m.target_config();
        let mut clctx = m.make_context();
        let mut fbc = FunctionBuilderContext::new();

        let mut sig = Signature::new(cc);
        sig.params.push(AbiParam::new(clt::I8X16));
        sig.params.push(AbiParam::new(clt::I8X16));
        sig.returns.push(AbiParam::new(clt::I8X16));
        let cid = m.declare_function("caller", Linkage::Local, &sig).unwrap();
        let mut f = ir::Function::with_name_signature(
            ir::UserFuncName::user(0, cid.index() as u32),
            sig.clone(),
        );
        {
            let sr = f.import_signature(sig);
            let fr = f.import_function(ir::ExtFuncData {
                name: ir::ExternalName::LibCall(ir::LibCall::X86Pshufb),
                signature: sr,
                colocated: false,
                patchable: false,
            });
            let mut b = FunctionBuilder::new(&mut f, &mut fbc);
            let block = b.create_block();
            b.append_block_params_for_function_params(block);
            b.switch_to_block(block);
            b.seal_block(block);
            let a = b.block_params(block)[0];
            let msk = b.block_params(block)[1];
            let call = b.ins().call(fr, &[a, msk]);
            let r = b.func.dfg.inst_results(call)[0];
            b.ins().return_(&[r]);
            b.finalize(cfg);
        }
        clctx.func = f;
        m.define_function(cid, &mut clctx).unwrap();
        m.clear_context(&mut clctx);

        x86_pshufb_helper(&mut m, &mut clctx, &mut fbc, cc, cfg);

        let product = m.finish();
        // `get_symbol` resolves the libcall's name with this same lookup;
        // it must hit the local definition — an `Undefined` import would
        // mean the libcall isn't satisfied inside the object.
        let sym = product
            .object
            .symbol_id(b"__cranelift_x86_pshufb")
            .expect("__cranelift_x86_pshufb symbol");
        assert!(!product.object.symbol(sym).is_undefined());
    }

    #[test]
    fn small_copy_helper_emits_valid_local_def() {
        let mut fb = settings::builder();
        fb.set("is_pic", "true").unwrap();
        fb.set("enable_verifier", "true").unwrap();
        let flags = settings::Flags::new(fb);
        let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
            .unwrap()
            .finish(flags)
            .unwrap();
        let b = ObjectBuilder::new(isa.clone(), "t".to_string(), default_libcall_names()).unwrap();
        let mut m = ObjectModule::new(b);
        let cc = isa.default_call_conv();
        let cfg = m.target_config();
        let pt = cfg.pointer_type();
        let mut clctx = m.make_context();
        let mut fbc = FunctionBuilderContext::new();
        for (memcpy, name) in [(true, "__pliron_small_memcpy"), (false, "__pliron_small_memmove")] {
            let mut sig = Signature::new(cc);
            sig.params.push(AbiParam::new(pt));
            sig.params.push(AbiParam::new(pt));
            sig.params.push(AbiParam::new(pt));
            sig.returns.push(AbiParam::new(pt));
            let fid = m.declare_function(name, Linkage::Local, &sig).unwrap();
            small_copy_helper(&mut m, fid, memcpy, &mut clctx, &mut fbc, cc, cfg, true, true);
        }
        let product = m.finish();
        for name in [b"__pliron_small_memcpy".as_slice(), b"__pliron_small_memmove".as_slice()] {
            let sym = product.object.symbol_id(name).expect("helper symbol");
            assert!(!product.object.symbol(sym).is_undefined());
        }
    }

    #[test]
    fn va_tramp_frames_nest() {
        va_tramps_push();
        va_tramps_insert("outer".to_string());
        va_tramps_push();
        va_tramps_insert("inner".to_string());
        assert_eq!(
            va_tramps_pop().into_iter().collect::<Vec<_>>(),
            vec!["inner".to_string()]
        );
        assert_eq!(
            va_tramps_pop().into_iter().collect::<Vec<_>>(),
            vec!["outer".to_string()]
        );
    }
}

/// Result of running the wasm module through the CLIF pipeline: per-function
/// optimized CLIF plus symbol tables for resolving FuncRef/GlobalValue.
pub struct WasmClif {
    /// (symbol name, optimized CLIF) — one per `st.funcs` entry with a
    /// body, only when `consume` was `None` (streamed consumers empty
    /// the functions as they run).
    pub funcs: Vec<(String, ir::Function)>,
    /// FuncId::index() -> declared symbol name.
    pub fn_names: Vec<String>,
    /// DataId::index() -> declared symbol name.
    pub data_names: Vec<String>,
}

/// pliron -> CLIF -> pliron-clif-opt pipeline for the wasm backend
/// (`wasm::lower_to_wasm_clif`). Serial and single-context: wasm objects are
/// small enough that the worker pool buys little, and this reuses the same
/// FnLower + run_pipeline code path as `lower_to_object` without it.
///
/// The `ObjectModule` is pure bookkeeping (it is never finished into an
/// object): FnLower needs it for `declare_*_in_func`. It stays on the host
/// ISA — wasm32 is not a Cranelift target — but `FnLower.tcfg` overrides
/// the pointer width to 32 bits so `func_addr`/`symbol_value`/`stack_addr`
/// produce i32 values matching the wasm32 leaf types. The CLIF is then
/// internally consistent (all pointer values i32); the ISA-aware verifier
/// checks (`verify_is_address`, `global_type`) don't apply, so
/// `PLIRON_VERIFY` verifies with flags only, same as the pipeline's
/// per-step checks.
///
/// The `Context` comes through a slot: under `PLIRON_LOWERFREE` an owned
/// one is dropped once phase (A) has lowered every function, before the
/// pipeline drains (see [`lowerfree`]). The caller must have read
/// everything it needs from the `Context` beforehand.
///
/// `consume`, when set, runs on each finished function in declaration
/// order as phase (B) drains (fn names, data names, symbol, CLIF) — the
/// caller translates to a waffle body there so the whole CGU's optimized
/// CLIF is never resident at once. `None` returns all functions in
/// [`WasmClif::funcs`] as before (`PLIRON_WASM_STREAM=0`).
pub fn lower_clif_wasm(
    ctx_slot: &mut CtxSlot<'_>,
    st: &State,
    host: &dyn Host,
    cgu: &str,
    unwind: bool,
    simd: bool,
    consume: Option<&mut dyn FnMut(&[String], &[String], &str, ir::Function)>,
) -> WasmClif {
    let ctx: &Context = ctx_slot.get();
    va_tramps_push();
    // `PLIRON_LOWERFREE`: nothing below phase (A) reads `ctx`.
    let free_ctx = lowerfree() && st.dbg.is_none();
    // wasm32 is not a Cranelift target; the bookkeeping ObjectModule and
    // FnLower run on the *host* ISA (see the doc comment). The ISA is never
    // used to emit machine code, so flags/features do not matter beyond
    // `enable_verifier` under debug builds.
    use cranelift_codegen::settings::Configurable as _;
    let mut fb = cranelift_codegen::settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set(
        "enable_verifier",
        if cfg!(debug_assertions) {
            "true"
        } else {
            "false"
        },
    )
    .unwrap();
    let flags = cranelift_codegen::settings::Flags::new(fb);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .expect("cranelift host isa")
        .finish(flags)
        .expect("cranelift host isa flags");
    let b = ObjectBuilder::new(isa.clone(), cgu.to_string(), default_libcall_names()).unwrap();
    let mut m = ObjectModule::new(b);
    // Emitted CLIF uses i32 pointers and the neutral SysV default callconv
    // (not the host's AppleAarch64, which would pull in the Darwin variadic
    // padding path).
    let tcfg = TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: target_lexicon::PointerWidth::U32,
        page_size_align_log2: isa.page_size_align_log2(),
    };
    assert!(
        st.target.is_wasm() && u32::from(tcfg.pointer_bits()) == st.target.ptr_bits,
        "lower_clif_wasm: State::target is {:?}",
        st.target
    );
    let cc = CallConv::SystemV;
    let internal = internal_fns(ctx, st);
    let cc_of = |n: &str| {
        if internal.contains(n) || is_tail_fn(isa.triple(), &st.funcs[n]) {
            CallConv::Tail
        } else {
            cc
        }
    };
    let mut ids: FxHashMap<String, Sym> = FxHashMap::default();
    for (n, f) in &st.funcs {
        if st.dead_fns.contains(n) {
            continue;
        }
        let sig = make_sig(ctx, f.ty, &f.exts, cc_of(n));
        let mut l = f.linkage;
        if l == Linkage::Import && has_body(ctx, f.op) {
            l = Linkage::Export;
        }
        let decl_sym = if l == Linkage::Import {
            st.xdedup_import_alias
                .get(n.as_str())
                .map_or(n.as_str(), String::as_str)
        } else {
            n.as_str()
        };
        let id = m
            .declare_function(crate::obj_sym(decl_sym), l, &sig)
            .unwrap_or_else(|e| panic!("declare {n} (as {decl_sym}): {e}"));
        ids.insert(n.clone(), Sym::F(id, f.ty));
    }
    for (n, g) in &st.globals {
        if ids.contains_key(n) {
            continue;
        }
        let l = if g.linkage == Linkage::Import && g.init.is_some() {
            Linkage::Export
        } else {
            g.linkage
        };
        let id = m
            .declare_data(crate::obj_sym(n), l, g.mutable, g.tls)
            .unwrap_or_else(|e| panic!("declare {n}: {e}"));
        ids.insert(n.clone(), Sym::D(id, g.tls));
    }
    // panic=unwind: emulated EH driven by `__pliron_eh`, an 8-byte
    // {flag, exn} data word the wasm linker synthesizes (see FL::eh_addr).
    let eh_data = if unwind {
        Some(
            m.declare_data("__pliron_eh", Linkage::Import, true, false)
                .unwrap(),
        )
    } else {
        None
    };
    let cfg = tcfg;
    let mut fbc = FunctionBuilderContext::new();
    let mut clctx = m.make_context();
    let fn_flags = crate::pipeline::FnFlags {
        jumpthread: st.jumpthread,
        unreach: st.unreach,
        peep: st.peep,
        tailmerge: st.tailmerge,
        taildup: st.taildup,
        tailrec: st.tailrec,
        loadfwd: st.loadfwd,
        slot_dse: st.slot_dse,
        dse: st.dse,
        indvars: st.indvars,
        licm: st.licm,
        loopidiom: st.loopidiom,
        loopvec: st.loopvec,
        bcheck: st.bcheck,
        slp: st.slp,
        keep_dbg_slots: st.dbg.as_ref().is_some_and(|d| d.keep_slots),
    };
    let mut decl_names: Vec<String> = Vec::new();
    for (id, d) in m.declarations().get_functions() {
        if decl_names.len() <= id.index() {
            decl_names.resize(id.index() + 1, String::new());
        }
        decl_names[id.index()] = d.name.clone().unwrap_or_default();
    }
    // The per-function CLIF pipeline rides the same phase-(B) pool as
    // native objects (pipeline only: `JobShared::wasm`); lowering and the
    // waffle emitter stay serial. `x64`/`cmp64`/`has_eh` off as before.
    let par = crate::env_get("PLIRON_PAR").and_then(|v| v.parse::<usize>().ok());
    let nthreads = if crate::config::bisect_limit().is_some() || par == Some(0) {
        1
    } else {
        par.unwrap_or_else(default_par)
            .min(st.funcs.len().max(1))
            .max(1)
    };
    let shared = Arc::new(JobShared {
        dbg: st.dbg.is_some(),
        isa: isa.clone(),
        fn_isas: FxHashMap::default(),
        target: st.target,
        tcfg: cfg,
        simd,
        x64: false,
        cmp64: false,
        has_eh: false,
        verify_env: crate::env_set("PLIRON_VERIFY"),
        verify_full_env: crate::env_is("PLIRON_VERIFY", "full"),
        fn_flags,
        region_parent: st.region_parent.clone(),
        prof: host.prof().clone(),
        fn_names: decl_names,
        wasm: true,
        shed: free_ctx,
        const_tables: FxHashMap::default(),
        fastcc: false,
    });
    let mut scratch = FlScratch::default();
    let lowcap = crate::env_get("PLIRON_WASM_LOWCAP")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut produce = |emit: &mut dyn FnMut(&ObjectModule, usize, FnJob)| {
    for (idx, (n, f)) in st.funcs.iter().enumerate() {
        if !has_body(ctx, f.op) || st.dead_fns.contains(n) {
            continue;
        }
        CUR_FN.with(|c| c.borrow_mut().clone_from(n));
        let Sym::F(id, _) = ids[n] else {
            unreachable!()
        };
        clctx.func.signature = make_sig(ctx, f.ty, &f.exts, cc_of(n));
        let (
            nonnull,
            vfacts,
            derived,
            frozen,
            noalias,
            scoped_na,
            deref,
            nowrite,
            call_frozen,
            nounwind,
            scoped,
            invariant,
            operand_frozen,
            block_region,
            prof,
            lifetimes,
            nocap,
            wclean,
            undef,
        ) = {
            let b = FunctionBuilder::new(&mut clctx.func, &mut fbc);
            let mut fl = FnLower {
                ctx,
                st,
                m: &mut m,
                ids: &ids,
                b,
                vals: std::mem::take(&mut scratch.vals),
                cconst: std::mem::take(&mut scratch.cconst),
                blocks: std::mem::take(&mut scratch.blocks),
                frefs: std::mem::take(&mut scratch.frefs),
                cfrefs: std::mem::take(&mut scratch.cfrefs),
                gvs: std::mem::take(&mut scratch.gvs),
                terminated: false,
                cc,
                tcfg,
                internal: &internal,
                own_tail: internal.contains(n) || is_tail_fn(isa.triple(), f),
                noret_trap: false,
                noret_next: 0,
                noret_last: 0,
                wasm: true,
                // The simd128 target feature, as `lower_clif_wasm`'s `simd`
                // parameter and `Pipe::simd`: without it the waffle emitter
                // has no scalar fallback for vector memory ops, so the
                // memcpy/memset expansion must not build any.
                vec128: simd,
                fn_has_ssse3: false,
                fn_has_avx2: false,
                fn_has_fma: false,
                fn_has_fp16: false,
                fn_has_bf16: false,
                exn: None,
                vars: std::mem::take(&mut scratch.vars),
                nonnull: FxHashSet::default(),
                vfacts: Default::default(),
                derived: pliron_clif_opt::vmap::VMap::default(),
                frozen: FxHashMap::default(),
                noalias: FxHashSet::default(),
                scoped_na: FxHashSet::default(),
                deref: FxHashMap::default(),
                call_frozen: FxHashMap::default(),
                scoped: FxHashMap::default(),
                invariant: FxHashSet::default(),
                block_region: FxHashMap::default(),
                nowrite: FxHashMap::default(),
                nounwind: FxHashSet::default(),
                lifetimes: Vec::new(),
                nocap: FxHashMap::default(),
                    wclean: FxHashSet::default(),
                va_buf: None,
                va_fids: std::mem::take(&mut scratch.va_fids),
                eh_data,
                eh_tls_v: None,
                eject: None,
                opnds: std::mem::take(&mut scratch.opnds),
                succs: std::mem::take(&mut scratch.succs),
                lowerfold: crate::pass_enabled("PLIRON_LOWERFOLD"),
                ltundef: crate::env_is("PLIRON_LTUNDEF", "1"),
                ltzero: FxHashSet::default(),
                undef: Vec::new(),
                ltloops: FxHashSet::default(),
                cycles: FxHashSet::default(),
                cyc_all: Default::default(),
                small_fn: false,
                ltdom: None,
                dbg_slots: Default::default(),
                small_copy_fids: [None; 2],
            };
            fl.lower(f.op);
            let lifetimes = fl
                .lifetimes
                .iter()
                .filter_map(|&(p, size, anchor, b, start)| {
                    fl.vals
                        .get(&p)
                        .or_else(|| fl.cconst.get(&p))
                        .and_then(|vs| vs.first().copied())
                        .map(|v| {
                            (
                                crate::slotmerge::marker_slots_lt(fl.b.func, v, size, crate::env_is("PLIRON_SLOTPROM_LT", "1")),
                                anchor,
                                b,
                                start,
                            )
                        })
                })
                .collect();
            fl.b.finalize(cfg);
            let operand_frozen = operand_frozen_of(fl.st, &fl.vals, &fl.cconst);
            let prof = fl
                .block_region
                .iter()
                .filter_map(|(&cb, &rb)| st.prof_bcount.get(rb).map(|&c| (cb, c)))
                .collect();
            retake_scratch!(
                scratch, fl, vals, cconst, blocks, frefs, cfrefs, gvs, vars, va_fids, opnds,
                succs
            );
            (
                fl.nonnull,
                fl.vfacts,
                fl.derived,
                fl.frozen,
                fl.noalias,
                fl.scoped_na,
                fl.deref,
                fl.nowrite,
                fl.call_frozen,
                fl.nounwind,
                fl.scoped,
                fl.invariant,
                operand_frozen,
                fl.block_region,
                prof,
                lifetimes,
                fl.nocap,
                fl.wclean,
                fl.undef,
            )
        };
        if crate::env_is("PLIRON_UNDEFPHI", "1") {
            pliron_clif_opt::undefphi::run(&mut clctx.func, &undef);
        }
        let uen_syms = uen_syms_of(&m, &clctx.func);
        let corpus_syms = corpus_syms_of(&m, ctx, st, &clctx.func, undef);
        let job = FnJob {
                name: n.clone(),
                id,
                dbg_slots: Default::default(),
                dbg_vars: None,
                align: st.fn_align.get(n.as_str()).copied().unwrap_or(0),
                func: std::mem::replace(&mut clctx.func, ir::Function::new()),
                nonnull,
                vfacts,
                derived,
                frozen,
                noalias,
                scoped_na,
                deref,
                nowrite,
                call_frozen,
                nounwind,
                scoped,
                invariant,
                operand_frozen,
                region_nn: FxHashMap::default(),
                fact_bits: cranelift_codegen::entity::SecondaryMap::new(),
                block_region,
                prof,
                lifetimes,
                nocap,
                wclean,
                uen_syms,
                corpus_syms,
                sh: shared.clone(),
                stats: crate::pipeline::Stats::default(),
                err: None,
                code: None,
                dump: crate::env_get("PLIRON_CLIF").is_some_and(|s| n.contains(&s)),
                unopt: st.unopt || st.dead_unopt.contains(n),
                fcc: None,
                target_features: 0,
                copyleaf: None,
                copyleaf_n: 0,
            };
        m.clear_context(&mut clctx);
        emit(&m, idx, job);
    }
    };
    let sync_decls = |m: &ObjectModule, fn_names: &mut Vec<String>, data_names: &mut Vec<String>| {
        let decls = m.declarations();
        for (id, d) in decls.get_functions().skip(fn_names.len()) {
            if fn_names.len() <= id.index() {
                fn_names.resize(id.index() + 1, String::new());
            }
            fn_names[id.index()] = d.name.clone().unwrap_or_default();
        }
        for (id, d) in decls.get_data_objects().skip(data_names.len()) {
            if data_names.len() <= id.index() {
                data_names.resize(id.index() + 1, String::new());
            }
            data_names[id.index()] = d.name.clone().unwrap_or_default();
        }
    };
    let (fn_names, data_names, out) = if lowcap > 0
        && let Some(consume_cb) = consume
    {
        // Bounded phase-(A) queue (`PLIRON_WASM_LOWCAP=N`, opt-in):
        // stream finished jobs in declaration order into `consume` (waffle)
        // during lowering so at most `N` CLIF `FnJob`s sit resident while
        // the pliron `Context` is still live.
        let mut fn_names: Vec<String> = Vec::new();
        let mut data_names: Vec<String> = Vec::new();
        let mut wcl = cranelift_codegen::Context::new();
        let mut done: std::collections::BTreeMap<usize, FnJob> = std::collections::BTreeMap::new();
        let mut sent: Vec<usize> = Vec::new();
        let mut next = 0usize;
        let mut got = 0usize;
        let pool = (nthreads > 1).then(fn_pool);
        let (dtx, drx) = if nthreads > 1 {
            pliron_cfg::jearena::bind_thread();
            let (tx, rx) = std::sync::mpsc::channel::<(usize, std::thread::Result<FnJob>)>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let drain_ready = |done: &mut std::collections::BTreeMap<usize, FnJob>,
                           sent: &[usize],
                           next: &mut usize,
                           fn_names: &[String],
                           data_names: &[String],
                           consume_cb: &mut dyn FnMut(&[String], &[String], &str, ir::Function)| {
            while *next < sent.len() {
                match done.remove(&sent[*next]) {
                    Some(mut j) => {
                        let cf = std::mem::replace(&mut j.func, ir::Function::new());
                        consume_cb(fn_names, data_names, &j.name, cf);
                        *next += 1;
                    }
                    None => break,
                }
            }
        };
        produce(&mut |m_ref, idx, mut job| {
            sync_decls(m_ref, &mut fn_names, &mut data_names);
            if let (Some(tx), Some(rx), Some(p)) = (&dtx, &drx, pool) {
                sent.push(idx);
                fn_pool_push(
                    p,
                    GMsg {
                        i: idx,
                        j: job,
                        done: tx.clone(),
                    },
                );
                while let Ok((i, res)) = rx.try_recv() {
                    match res {
                        Ok(j) => {
                            done.insert(i, j);
                            got += 1;
                        }
                        Err(pv) => std::panic::resume_unwind(pv),
                    }
                }
                drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
                while sent.len() - next >= lowcap {
                    if let Ok((i, res)) = rx.try_recv() {
                        match res {
                            Ok(j) => {
                                done.insert(i, j);
                                got += 1;
                            }
                            Err(pv) => std::panic::resume_unwind(pv),
                        }
                        drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
                        continue;
                    }
                    if let Some(GMsg { i, mut j, done: d }) = fn_pool_pop(p) {
                        let sh = j.sh.clone();
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_job(&mut j, &mut wcl, &sh);
                            j
                        }));
                        let _ = d.send((i, res));
                        continue;
                    }
                    match rx.recv() {
                        Ok((i, Ok(j))) => {
                            done.insert(i, j);
                            got += 1;
                            drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
                        }
                        Ok((_, Err(pv))) => std::panic::resume_unwind(pv),
                        Err(e) => panic!("fn pool disconnected: {e}"),
                    }
                }
            } else {
                let sh = job.sh.clone();
                run_job(&mut job, &mut wcl, &sh);
                let cf = std::mem::replace(&mut job.func, ir::Function::new());
                consume_cb(&fn_names, &data_names, &job.name, cf);
            }
        });
        drop(dtx);
        pliron_cfg::mark(&format!("wasm-pA {cgu}"));
        if free_ctx {
            let t = std::time::Instant::now();
            ctx_slot.release();
            pliron_cfg::trace("*lowerfree*", t.elapsed().as_secs_f64() * 1e3, cgu);
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::stats", "lowerfree {cgu}: pliron Context released after phase (A)");
            }
        }
        sync_decls(&m, &mut fn_names, &mut data_names);
        if let (Some(rx), Some(p)) = (drx, pool) {
            while got < sent.len() {
                if let Ok((i, res)) = rx.try_recv() {
                    match res {
                        Ok(j) => {
                            done.insert(i, j);
                            got += 1;
                        }
                        Err(pv) => std::panic::resume_unwind(pv),
                    }
                    drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
                    continue;
                }
                if let Some(GMsg { i, mut j, done: d }) = fn_pool_pop(p) {
                    let sh = j.sh.clone();
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_job(&mut j, &mut wcl, &sh);
                        j
                    }));
                    let _ = d.send((i, res));
                    continue;
                }
                match rx.recv() {
                    Ok((i, Ok(j))) => {
                        done.insert(i, j);
                        got += 1;
                        drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
                    }
                    Ok((_, Err(pv))) => std::panic::resume_unwind(pv),
                    Err(e) => panic!("fn pool disconnected: {e}"),
                }
            }
            drain_ready(&mut done, &sent, &mut next, &fn_names, &data_names, consume_cb);
        }
        (fn_names, data_names, Vec::new())
    } else {
    let mut produce_plain = |emit: &mut dyn FnMut(usize, FnJob)| {
        produce(&mut |_, i, j| emit(i, j));
    };
    let pending = start_jobs(nthreads, &mut produce_plain);
    pliron_cfg::mark(&format!("wasm-pA {cgu}"));
    if free_ctx {
        // Phase (A) was the last reader of the pliron `Context`.
        let t = std::time::Instant::now();
        ctx_slot.release();
        pliron_cfg::trace("*lowerfree*", t.elapsed().as_secs_f64() * 1e3, cgu);
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "lowerfree {cgu}: pliron Context released after phase (A)");
        }
    }
    // FnLower can declare more symbols mid-lower (libcalls, va_fids, lazy
    // data refs), so the tables are built after `produce` — and before
    // `finish_jobs` so a streaming `consume` sees them too.
    let mut fn_names: Vec<String> = Vec::new();
    let mut data_names: Vec<String> = Vec::new();
    sync_decls(&m, &mut fn_names, &mut data_names);
    let mut wrapped;
    let consume2: Option<&mut dyn FnMut(&str, ir::Function)> = match consume {
        Some(c) => {
            wrapped = |n: &str, cf: ir::Function| c(&fn_names, &data_names, n, cf);
            Some(&mut wrapped)
        }
        None => None,
    };
    let out: Vec<(String, ir::Function)> = finish_jobs(pending, cgu, consume2)
        .into_iter()
        .map(|j| (j.name, j.func))
        .collect();
    (fn_names, data_names, out)
    };
    pliron_cfg::mark(&format!("wasm-pB {cgu}"));
    CUR_FN.with(|c| c.borrow_mut().clear());
    va_tramps_pop();
    WasmClif {
        funcs: out,
        fn_names,
        data_names,
    }
}

/// Mach-O caps section ordinals at 255 (n_sect is a u8), so all globals that
/// share a `#[link_section]`/`linkme` name must land in one section. The
/// module already declared their symbols (undefined); define them here in a
/// single section per name.
// r[impl native.obj.macho-ordinals]
fn emit_merged_custom_sections(
    obj: &mut object::write::Object<'_>,
    globals: Vec<(
        String,
        Vec<u8>,
        u64,
        Vec<(u64, String, i64)>,
        bool,
        bool,
        String,
        Linkage,
    )>,
) {
    use object::write::{Relocation, Symbol as WSymbol, SymbolSection};
    use object::{
        RelocationEncoding, RelocationFlags, RelocationKind, SectionKind, SymbolFlags, SymbolKind,
        SymbolScope, macho,
    };
    // Group by parsed (segment, section) name; the merged kind must satisfy
    // every member.
    let mut order: Vec<String> = Vec::new();
    let mut groups: FxHashMap<String, (bool, bool, macho::SectionFlags)> = FxHashMap::default();
    for (_, _, _, relocs, writable, _, secname, _) in &globals {
        let (seg, sec, flags) = parse_macho_section(secname);
        let key = format!("{seg},{sec}");
        let e = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (false, false, macho::S_REGULAR.to_flags())
        });
        e.0 |= *writable;
        e.1 |= !relocs.is_empty();
        e.2 |= flags;
    }
    let mut sections: FxHashMap<String, object::write::SectionId> = FxHashMap::default();
    for key in order {
        let (writable, has_relocs, flags) = groups[&key];
        let kind = if writable {
            SectionKind::Data
        } else if has_relocs {
            SectionKind::ReadOnlyDataWithRel
        } else {
            SectionKind::ReadOnlyData
        };
        let (seg, sec) = key.split_once(',').unwrap();
        let sid = obj.add_section(seg.as_bytes().to_vec(), sec.as_bytes().to_vec(), kind);
        obj.section_mut(sid).flags = object::SectionFlags::MachO { flags, reserved2: 0 };
        sections.insert(key.clone(), sid);
    }
    for (name, bytes, align, relocs, _, used, secname, linkage) in globals {
        let (seg, sec, _) = parse_macho_section(&secname);
        let sid = sections[&format!("{seg},{sec}")];
        let off = obj.append_section_data(sid, &bytes, align);
        let sym = match obj.symbol_id(name.as_bytes()) {
            Some(s) => s,
            None => obj.add_symbol(WSymbol {
                name: name.clone().into_bytes(),
                value: 0,
                size: 0,
                kind: SymbolKind::Data,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            }),
        };
        obj.symbol_mut(sym).scope = match linkage {
            Linkage::Export | Linkage::Preemptible => SymbolScope::Dynamic,
            Linkage::Hidden => SymbolScope::Linkage,
            _ => SymbolScope::Compilation,
        };
        obj.set_symbol_data(sym, sid, off, bytes.len() as u64);
        if used {
            if let SymbolFlags::MachO { n_desc, .. } = obj.symbol_flags_mut(sym) {
                *n_desc |= macho::N_NO_DEAD_STRIP;
            }
        }
        for (o, s, a) in relocs {
            let target = obj
                .symbol_id(s.as_bytes())
                .unwrap_or_else(|| panic!("reloc to undeclared symbol {s} in {name}"));
            obj.add_relocation(
                sid,
                Relocation {
                    offset: off + o,
                    symbol: target,
                    addend: a,
                    flags: RelocationFlags::Generic {
                        kind: RelocationKind::Absolute,
                        encoding: RelocationEncoding::Generic,
                        size: 64,
                    },
                },
            )
            .unwrap();
        }
    }
}

/// `#[link_section]` values carry the full `seg,sec[,type[,attrs]]` Mach-O
/// form; split the name out and translate the flags (same table as
/// cranelift-object's parse_section).
fn parse_macho_section(section: &str) -> (&str, &str, object::macho::SectionFlags) {
    use object::macho::*;
    const TYPES: &[(&str, SectionType)] = &[
        ("regular", S_REGULAR),
        ("zerofill", S_ZEROFILL),
        ("cstring_literals", S_CSTRING_LITERALS),
        ("4byte_literals", S_4BYTE_LITERALS),
        ("8byte_literals", S_8BYTE_LITERALS),
        ("literal_pointers", S_LITERAL_POINTERS),
        ("non_lazy_symbol_pointers", S_NON_LAZY_SYMBOL_POINTERS),
        ("lazy_symbol_pointers", S_LAZY_SYMBOL_POINTERS),
        ("mod_init_funcs", S_MOD_INIT_FUNC_POINTERS),
        ("mod_term_funcs", S_MOD_TERM_FUNC_POINTERS),
        ("coalesced", S_COALESCED),
        ("interposing", S_INTERPOSING),
        ("16byte_literals", S_16BYTE_LITERALS),
        ("thread_local_regular", S_THREAD_LOCAL_REGULAR),
        ("thread_local_zerofill", S_THREAD_LOCAL_ZEROFILL),
        ("thread_local_variables", S_THREAD_LOCAL_VARIABLES),
        (
            "thread_local_variable_pointers",
            S_THREAD_LOCAL_VARIABLE_POINTERS,
        ),
        (
            "thread_local_init_function_pointers",
            S_THREAD_LOCAL_INIT_FUNCTION_POINTERS,
        ),
    ];
    const ATTRS: &[(&str, SectionFlags)] = &[
        ("pure_instructions", S_ATTR_PURE_INSTRUCTIONS),
        ("no_toc", S_ATTR_NO_TOC),
        ("strip_static_syms", S_ATTR_STRIP_STATIC_SYMS),
        ("no_dead_strip", S_ATTR_NO_DEAD_STRIP),
        ("live_support", S_ATTR_LIVE_SUPPORT),
        ("self_modifying_code", S_ATTR_SELF_MODIFYING_CODE),
        ("debug", S_ATTR_DEBUG),
    ];
    let mut parts = section.split(',');
    let seg = parts.next().unwrap();
    let Some(sec) = parts.next() else {
        return ("", section, S_REGULAR.to_flags());
    };
    // No type given: LLVM reuses the section MCObjectFileInfo predefined
    // under that name, so `__DATA,__mod_init_func` (the `ctor` crate's
    // spelling) is a constructor list dyld runs, not S_REGULAR data.
    let ty = parts.next().unwrap_or(match (seg, sec) {
        ("__DATA", "__mod_init_func") => "mod_init_funcs",
        ("__DATA", "__mod_term_func") => "mod_term_funcs",
        _ => "regular",
    });
    let mut flags = TYPES
        .iter()
        .find(|(n, _)| *n == ty)
        .unwrap_or_else(|| panic!("unsupported Mach-O section type `{ty}` in `{section}`"))
        .1
        .to_flags();
    if let Some(attrs) = parts.next() {
        for a in attrs.split('+') {
            flags |= ATTRS
                .iter()
                .find(|(n, _)| *n == a)
                .unwrap_or_else(|| {
                    panic!("unsupported Mach-O section attribute `{a}` in `{section}`")
                })
                .1;
        }
    }
    (seg, sec, flags)
}

/// Immutable, relocation-free data objects of 2..=4096 bytes (1..=4096 when
/// `PLIRON_CONST_BYTE=1`), by `DataId` index (see `Pipe::const_tables`).
/// (From 2 bytes, not 16, since `memcmpk` reads short literals:
/// `starts_with(b"\xFF\xFE")`; from 1 byte for single-byte literals like
/// `"i"`/`"s"`/`"n"`.)
fn const_tables(ctx: &Context, st: &State, ids: &FxHashMap<String, Sym>) -> FxHashMap<u32, Arc<[u8]>> {
    let min_size = if crate::env_is("PLIRON_CONST_BYTE", "1") { 1 } else { 2 };
    let mut out = FxHashMap::default();
    for (n, g) in st.globals.iter() {
        let (Some(init), false, false) = (g.init, g.mutable, g.tls) else { continue };
        let Some(Sym::D(id, _)) = ids.get(n).copied() else { continue };
        let (size, _) = size_align(ctx, init.get_type(ctx));
        if !(min_size..=4096).contains(&size) {
            continue;
        }
        let mut bytes = vec![0u8; size as usize];
        let mut relocs = Vec::new();
        write_const(ctx, st, init, 0, &mut bytes, &mut relocs);
        if relocs.is_empty() {
            out.insert(id.as_u32(), Arc::from(bytes));
        }
    }
    for (n, b) in &st.extern_bytes {
        if let Some(Sym::D(id, false)) = ids.get(n).copied() {
            out.entry(id.as_u32()).or_insert_with(|| b.clone());
        }
    }
    out
}

pub fn write_const(
    ctx: &Context,
    st: &State,
    v: Value,
    off: u64,
    bytes: &mut [u8],
    relocs: &mut Vec<(u64, String, i64)>,
) {
    let ty = v.get_type(ctx);
    match st
        .consts
        .get(v)
        .unwrap_or_else(|| panic!("non-constant value in initializer"))
    {
        ConstVal::Bits(b) => {
            let (s, _) = size_align(ctx, ty);
            let le = b.to_le_bytes();
            bytes[off as usize..(off + s) as usize].copy_from_slice(&le[..s as usize]);
        }
        ConstVal::Zero | ConstVal::Undef => {}
        ConstVal::Bytes(bs) => bytes[off as usize..off as usize + bs.len()].copy_from_slice(bs),
        ConstVal::Agg(elems) => {
            let offs: Vec<u64> = match classify(ctx, ty) {
                TyK::Struct(fs, packed) => struct_offsets(ctx, &fs, packed).0,
                TyK::Array(e, n) => (0..n).map(|i| i * size_align(ctx, e).0).collect(),
                TyK::Vector(e, n) => (0..n as u64).map(|i| i * size_align(ctx, e).0).collect(),
                k => panic!("aggregate constant of {k:?}"),
            };
            for (e, o) in elems.iter().zip(offs) {
                write_const(ctx, st, *e, off + o, bytes, relocs);
            }
        }
        ConstVal::Sym { sym, off: a } => relocs.push((off, sym.clone(), *a)),
    }
}

thread_local! {
    /// Symbol being lowered, for panic messages.
    static CUR_FN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// `%al=8` trampoline asm texts to assemble into the object (see `va_sym`
    /// and the variadic indirect-call path in `lower_call`).
    static VA_TRAMPS: std::cell::RefCell<Vec<FxHashSet<String>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Start one lowering's variadic-trampoline frame. CGU work can nest on a
/// worker thread when a phase-(B) drain steals another CGU job, so this is a
/// stack rather than one thread-local set: an inner module must not clear or
/// drain the outer module's trampolines.
fn va_tramps_push() {
    VA_TRAMPS.with(|v| v.borrow_mut().push(FxHashSet::default()));
}

fn va_tramps_insert(asm: String) {
    VA_TRAMPS.with(|v| {
        let mut v = v.borrow_mut();
        if v.is_empty() {
            v.push(FxHashSet::default());
        }
        v.last_mut().unwrap().insert(asm);
    });
}

fn va_tramps_pop() -> FxHashSet<String> {
    VA_TRAMPS.with(|v| v.borrow_mut().pop().unwrap_or_default())
}

/// `%al=8` + tail-`jmp` stub so foreign variadic callees dump all xmm regs.
/// Every CGU that calls `sym` emits its own copy, so the stubs are weak:
/// two CGUs of one crate in the same archive would otherwise collide.
fn va_tramp_asm(sym: &str, macho: bool) -> String {
    let sym = crate::obj_sym(sym);
    let t = format!("__pliron_va8.{sym}");
    if macho {
        format!(
            ".att_syntax\n.section __TEXT,__text,regular,pure_instructions\n.globl {t}\n.weak_definition {t}\n.private_extern {t}\n{t}:\nmov $8, %eax\njmp {sym}\n.text\n"
        )
    } else {
        format!(
            ".att_syntax\n.section .text.{t},\"ax\",@progbits\n.weak {t}\n.hidden {t}\n.type {t},@function\n{t}:\nmov $8, %eax\njmp {sym}\n.size {t}, .-{t}\n.text\n"
        )
    }
}

/// `%al=8` + `jmp *<reg>` stub for calls through variadic function pointers:
/// the fp is appended as a hidden last argument, landing in `reg`.
fn va_tramp_ind_asm(reg: &str, macho: bool) -> String {
    let t = format!("__pliron_va8_ind_{reg}");
    if macho {
        format!(
            ".att_syntax\n.section __TEXT,__text,regular,pure_instructions\n.globl {t}\n.weak_definition {t}\n.private_extern {t}\n{t}:\nmov $8, %eax\njmp *%{reg}\n.text\n"
        )
    } else {
        format!(
            ".att_syntax\n.section .text.{t},\"ax\",@progbits\n.weak {t}\n.hidden {t}\n.type {t},@function\n{t}:\nmov $8, %eax\njmp *%{reg}\n.size {t}, .-{t}\n.text\n"
        )
    }
}

/// May a lifetime marker's anchor step back over `i`? Yes for what touches
/// no memory and can be moved by a later pass: everything
/// `inst_predicates::is_pure_for_egraph` (private upstream) lets the egraph
/// re-place, i.e. side-effect-free non-loads and read-only loads.
fn marker_can_step_over(func: &ir::Function, i: ir::Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    if op.can_load() {
        return match func.dfg.insts[i] {
            ir::InstructionData::Load { opcode: ir::Opcode::Load, flags, .. } => {
                let f = func.dfg.mem_flags[flags];
                f.readonly() && f.notrap() && f.can_move()
            }
            _ => false,
        };
    }
    !(op.is_call()
        || op.is_branch()
        || op.is_terminator()
        || op.is_return()
        || op.can_trap()
        || op.other_side_effects()
        || op.can_store())
}

/// True when Cranelift's x86-64 ISLE lowers `shuffle(a, b, mask)` using pure
/// baseline SSE2 instructions (`punpck*`, `pshufd`, `shufps`, `pshuflw`,
/// `pshufhw`) without falling back to the `X86Pshufb` JIT libcall.
fn shuffle256_mask(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64, "256-bit shuffle mask must be 32 bytes");
    let mut mask = [0u8; 32];
    for (i, slot) in mask.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    mask
}

fn sse2_native_shuffle(mask: &[u8; 16]) -> bool {
    let raw = u128::from_le_bytes(*mask);
    if matches!(
        raw,
        0x1f0f_1e0e_1d0d_1c0c_1b0b_1a0a_1909_1808
            | 0x1707_1606_1505_1404_1303_1202_1101_1000
            | 0x1f1e_0f0e_1d1c_0d0c_1b1a_0b0a_1918_0908
            | 0x1716_0706_1514_0504_1312_0302_1110_0100
            | 0x1f1e_1d1c_0f0e_0d0c_1b1a_1918_0b0a_0908
            | 0x1716_1514_0706_0504_1312_1110_0302_0100
            | 0x1f1e_1d1c_1b1a_1918_0f0e_0d0c_0b0a_0908
            | 0x1716_1514_1312_1110_0706_0504_0302_0100
    ) {
        return true;
    }
    if (0..4).all(|i| {
        let b = mask[4 * i];
        b < 32 && b % 4 == 0 && (1..4).all(|k| mask[4 * i + k] == b + k as u8)
    }) {
        let (l0, l1, l2, l3) = (mask[0] < 16, mask[4] < 16, mask[8] < 16, mask[12] < 16);
        if (l0 == l1) && (l2 == l3) {
            return true;
        }
    }
    if (0..8).all(|i| {
        let b = mask[2 * i];
        b < 32 && b % 2 == 0 && mask[2 * i + 1] == b + 1
    }) {
        let all_lhs = mask.iter().all(|&b| b < 16);
        let all_rhs = mask.iter().all(|&b| (16..32).contains(&b));
        if all_lhs || all_rhs {
            let base = if all_lhs { 0u8 } else { 16u8 };
            let lo_id = (0..8).all(|k| mask[k] == base + k as u8);
            let hi_id = (8..16).all(|k| mask[k] == base + k as u8);
            if lo_id || hi_id {
                return true;
            }
        }
    }
    false
}

// r[impl clif.lower.leaves]
struct FnLower<'a, 'b> {
    ctx: &'a Context,
    st: &'a State,
    m: &'a mut dyn Module,
    ids: &'a FxHashMap<String, Sym>,
    b: FunctionBuilder<'b>,
    vals: FxHashMap<Value, Vals>,
    cconst: FxHashMap<Value, Vals>,
    blocks: FxHashMap<Ptr<BasicBlock>, Block>,
    frefs: FxHashMap<FuncId, FuncRef>,
    /// Call-only refs marked colocated: direct `call` (PLT32 under PIC) instead of
    /// loading the callee from the GOT and calling through a register.
    cfrefs: FxHashMap<FuncId, FuncRef>,
    gvs: FxHashMap<DataId, GlobalValue>,
    terminated: bool,
    cc: CallConv,
    /// Frontend target config: pointer width and callconv for emitted CLIF.
    /// The wasm path sets a 32-bit-pointer config so `func_addr`/
    /// `symbol_value`/`stack_addr`/call sigs produce i32 values matching
    /// the i32 leaf types (the bookkeeping `ObjectModule`'s ISA stays the
    /// host's).
    tcfg: TargetFrontendConfig,
    /// Local functions using our internal ABI (`CallConv::Tail`).
    internal: &'a rustc_hash::FxHashSet<String>,
    /// This function's own convention is `CallConv::Tail` (it is internal), so
    /// `return_call`/`return_call_indirect` are legal in its body.
    own_tail: bool,
    /// `PLIRON_NORETTRAP` (default on): the `unreachable` after a call to a
    /// noreturn callee (`CallInfo::noret`) traps with `TrapCode::NORETURN_CALL`,
    /// which Cranelift's emission drops when code follows.
    noret_trap: bool,
    /// The op just lowered was a noreturn call: 1 = plain call, 2 = invoke
    /// (`try_call`); 0 otherwise. `noret_last` is the value for the
    /// previous op while the current one lowers.
    noret_next: u8,
    noret_last: u8,
    /// Lowering for the wasm backend (i32 pointers, wasm32 C ABI): 128-bit
    /// libcall results go through a hidden sret pointer arg.
    wasm: bool,
    /// 128-bit vector memory ops may appear in the emitted code: wasm's
    /// `simd128` target feature (`wasm::target_features`, the same fact
    /// `Pipe::simd` carries). True on every native target — Cranelift
    /// legalizes vector loads/stores regardless of the host's SIMD — so
    /// this only gates the memcpy/memset inline expansion's wide chunks
    /// (`mem_chunks`, `small_copy_or_call`), which must stay scalar on a
    /// wasm build without `simd128`: a `v128.load`/`v128.store` there
    /// produces a module whose instructions its own `target_features`
    /// section disclaims (rustc's `cfg!(target_feature = "simd128")` is
    /// the same fact, and engines validating without simd128 reject it).
    vec128: bool,
    /// True when this function compiles with x86-64 SSSE3 enabled (either via
    /// crate ISA or per-function `#[target_feature]`), so arbitrary 16-byte
    /// CLIF `shuffle` masks lower natively via `pshufb` without an `X86Pshufb`
    /// libcall.
    fn_has_ssse3: bool,
    fn_has_avx2: bool,
    /// True when hardware fused multiply-add is available for this function
    /// (aarch64 NEON, or x86-64 with `fma`). When false, `llvm.fmuladd`
    /// (`PLIRON_FMULADD_SPLIT`) splits into `fmul + fadd` instead of calling
    /// `fmaf`/`fma`, matching LLVM's LangRef and x86-64 SSE2 lowering.
    fn_has_fma: bool,
    /// True when scalar `f16` arithmetic/compare/fma lowers natively to
    /// aarch64 `FEAT_FP16` instructions (`PLIRON_A64_SCALAR_F16=1` + `has_fp16`).
    fn_has_fp16: bool,
    /// True when ARMv8.6-A `bfcvt`/`bfcvtn`/`bfcvtn2` are enabled for `bf16`
    /// (`PLIRON_A64_BF16=1` on aarch64).
    fn_has_bf16: bool,
    exn: Option<cranelift_frontend::Variable>,
    /// Promoted allocas (sroa.rs): one variable per scalar leaf.
    vars: FxHashMap<Value, Vec<(cranelift_frontend::Variable, ClType)>>,
    /// Results of `!nonnull` memory loads.
    nonnull: FxHashSet<cranelift_codegen::ir::Value>,
    /// rustc's load ranges and no-wrap flags (`pliron_clif_opt::vfacts`).
    vfacts: pliron_clif_opt::vfacts::VFacts,
    /// Inbounds GEP result → base (null only if the base is).
    derived: pliron_clif_opt::vmap::VMap<cranelift_codegen::ir::Value>,
    /// Entry params pointing at frozen memory → dereferenceable bytes.
    frozen: FxHashMap<cranelift_codegen::ir::Value, u64>,
    /// Entry params rustc marks `noalias`.
    noalias: FxHashSet<cranelift_codegen::ir::Value>,
    /// The subset of `noalias` whose claim is region-scoped (clone args
    /// seeded from `region_frozen`/`region_noalias`): the pointee is
    /// disjoint only while the clone runs, so they stay out of
    /// function-wide `iso` sets.
    scoped_na: FxHashSet<cranelift_codegen::ir::Value>,
    /// `noalias` params' (dereferenceable bytes, writable) — 0 bytes = unknown.
    deref: FxHashMap<cranelift_codegen::ir::Value, (u64, bool)>,
    /// FuncRefs of calls to write-free functions (nowrite.rs).
    nowrite: FxHashMap<FuncRef, bool>,
    /// FuncRefs of calls → bitmask of arg positions bound to a callee param
    /// rustc marks `noalias readonly`: the callee can't write the pointee.
    call_frozen: FxHashMap<FuncRef, u64>,
    /// FuncRefs of calls to functions that can't unwind (`FuncInfo::nounwind`,
    /// asm stubs): every other plain call may unwind to our caller.
    nounwind: FxHashSet<FuncRef>,
    /// CLIF load inst → inlined-clone region id (`State::frozen_loads`):
    /// the load reads a `noalias readonly` pointee for the clone's
    /// duration, so LICM may hoist it to an in-region preheader without
    /// proving every in-loop writer can't clobber it.
    scoped: FxHashMap<ir::Inst, Ptr<BasicBlock>>,
    /// CLIF load insts from `!invariant.load` (`State::invariant`): the
    /// pointee never changes while the load's scope is live, so their
    /// locations forward across any store.
    invariant: FxHashSet<ir::Inst>,
    /// CLIF block → inlined-clone region id (`State::region_blocks`), the
    /// same id space `scoped` uses: pliron clone-entry block ptr.
    block_region: FxHashMap<ir::Block, Ptr<BasicBlock>>,
    /// `llvm.lifetime.{start,end}` markers, as (pointer operand, anchor
    /// instruction, block, is_start); the pointer is a pliron value — its
    /// CLIF form is resolved after lowering since an inlined alloca may
    /// lower after its marker. slotmerge turns these into use positions
    /// for the slot's live interval (MIR StorageLive/Dead).
    /// The marker's byte size (`None` when not a constant) follows the
    /// pointer: under `PLIRON_SLOTPROM_LT` a partial-slot marker is
    /// recorded as ambiguous (`slotmerge::marker_slots_lt`).
    lifetimes: Vec<(Value, Option<i128>, Option<ir::Inst>, ir::Block, bool)>,
    /// (call inst, arg index) pairs whose callee param rustc deduced
    /// `captures(none)` for — the pointer can't outlive the call, so
    /// slotmerge bounds the use instead of escaping the slot to
    /// function end.
    nocap: FxHashMap<(ir::Inst, u32), u64>,
    /// (call inst, arg index) pairs the callee provably never writes
    /// through at depth 0 (IPO `State::writefx` + rustc `readonly`
    /// operand attrs): with the position's `nocap` certifying no
    /// retention, an isolated root handed only through such positions
    /// survives the call unmodified (loadfwd).
    wclean: FxHashSet<(ir::Inst, u32)>,
    /// Hidden buffer-pointer param of a C-variadic function (`pliron.va.buf`).
    va_buf: Option<ir::Value>,
    /// `__pliron_va8.<sym>` trampoline imports declared for this module.
    va_fids: FxHashMap<String, FuncId>,
    /// Emulated EH on COFF: DataId of the `__pliron_eh` TLS slot.
    eh_data: Option<DataId>,
    /// Entry-block-hoisted `&__pliron_eh` address; all EH helpers read this.
    eh_tls_v: Option<ir::Value>,
    /// Shared early-return block used to propagate a pending "exception".
    eject: Option<Block>,
    /// Per-op operand/successor snapshot scratch — `lower_op` takes and
    /// refills these instead of allocating two `Vec`s per op.
    opnds: Vec<Value>,
    succs: Vec<Ptr<BasicBlock>>,
    /// `PLIRON_LOWERFOLD` memoized — was ~1M `config()` probes per
    /// regex-syntax compile from the per-op site in `lower_op_inner`.
    lowerfold: bool,
    /// `PLIRON_LTUNDEF=1`: a lifetime marker on a promoted alloca redefines
    /// its variables as zero (see the marker arm of `lower_intrinsic`).
    ltundef: bool,
    /// The blocks where `ltundef` emits its zeros (`lt_loop_blocks`).
    ltloops: FxHashSet<Ptr<BasicBlock>>,
    /// `PLIRON_MEMFAST_SMALL=loop`: the blocks on a CFG cycle
    /// (`cycle_blocks`); empty unless that mode is on.
    cycles: FxHashSet<Ptr<BasicBlock>>,
    /// Every block on a CFG cycle of the function (`all_cycle_blocks`),
    /// built the first time `const_bits` asks whether a load's block is
    /// on one; the region it was built for rides along.
    cyc_all: std::cell::OnceCell<(Ptr<pliron::region::Region>, FxHashSet<Ptr<BasicBlock>>)>,
    /// `PLIRON_MEMFAST_SMALLFN=<ops>` (opt-in): the function has at most
    /// that many IR ops, so its runtime-size copies are inline at every
    /// size like a loop's (`loop` mode). A small function that survives
    /// inlining is called often: lol_html's output sink closure (one
    /// `extend_from_slice` behind `&mut dyn FnMut`, 62.8k calls) paid
    /// libc's `memcpy` for each chunk of a few bytes.
    small_fn: bool,
    /// The zeros `ltundef` emits at markers. They are skipped when a later
    /// marker picks its anchor: a zero no read uses dies in the pipeline,
    /// and a marker anchored on a dead inst falls back to its whole block,
    /// blurring slotmerge's lifetimes (NestLimiter's error-kind temps
    /// stopped sharing a slot).
    ltzero: FxHashSet<ir::Inst>,
    /// `PLIRON_CORPUS`: the values that stand for `undef`: the zero a
    /// promoted variable restarts at (`ltundef`), the zero the SSA builder
    /// gives a variable read before any write, and `undef`/`poison`
    /// constants. The lowered function holds a plain 0 for each; the
    /// differential checker must not pin a byte made of one
    /// (`diffcheck::Syms::undef`).
    undef: Vec<ir::Value>,
    /// Lazily-built domtree for `sroa::lt_marker_bounded`'s marker/read
    /// ordering check.
    ltdom: Option<pliron_ir_opt::domcheck::Dom>,
    /// `-g`: see `FnJob::dbg_slots`.
    dbg_slots: pliron_clif_opt::dbglabel::DbgSlots,
    /// Per-CGU `FuncId`s for `__pliron_small_{memmove,memcpy}` (`[0]`/`[1]`).
    small_copy_fids: [Option<FuncId>; 2],
}

/// Tables `FnLower` rebuilds per function that are *not* extracted into
/// the `FnJob` — moved into each `FnLower` and taken back afterward so
/// their capacity survives to the next function instead of regrowing
/// ~10 hash tables from empty per function. Contents are cleared on
/// `retake`; only allocations persist.
#[derive(Default)]
struct FlScratch {
    vals: FxHashMap<Value, Vals>,
    cconst: FxHashMap<Value, Vals>,
    blocks: FxHashMap<Ptr<BasicBlock>, Block>,
    frefs: FxHashMap<FuncId, FuncRef>,
    cfrefs: FxHashMap<FuncId, FuncRef>,
    gvs: FxHashMap<DataId, GlobalValue>,
    vars: FxHashMap<Value, Vec<(cranelift_frontend::Variable, ClType)>>,
    va_fids: FxHashMap<String, FuncId>,
    opnds: Vec<Value>,
    succs: Vec<Ptr<BasicBlock>>,
    small_copy_fids: [Option<FuncId>; 2],
}

/// Decide whether a function fits `PLIRON_MEMFAST_SMALLFN`'s op (and optional
/// `PLIRON_MEMFAST_SMALLFN_MAX` runtime-size copy) budget.
/// Under `PLIRON_MEMFAST_SMALLFN_WARM=1`, blocks already marked cold by
/// `cold_blocks()` are excluded from the budget because `PLIRON_MEMFAST_NOCOLD`
/// already skips runtime-size copy expansion in cold blocks.
#[allow(clippy::too_many_arguments)]
pub fn small_fn_budget_ok(
    ctx: &Context,
    st: &State,
    pblocks: &[Ptr<BasicBlock>],
    cycles: &FxHashSet<Ptr<BasicBlock>>,
    is_cold: impl Fn(Ptr<BasicBlock>) -> bool,
    lim: usize,
    max_mem: usize,
    wasm: bool,
) -> bool {
    let smallfn_warm = crate::env_is("PLIRON_MEMFAST_SMALLFN_WARM", "1");
    let mut ops = 0usize;
    let mut mem_calls = 0usize;
    for &b in pblocks {
        if smallfn_warm && is_cold(b) {
            continue;
        }
        let bd = b.deref(ctx);
        ops += bd.iter(ctx).count();
        if ops > lim {
            return false;
        }
        if max_mem > 0 && !cycles.contains(&b) {
            for o in bd.iter(ctx) {
                if let Some(nm) = st.intrinsics.get(o)
                    && matches!(nm.as_str(), "llvm.memcpy" | "llvm.memmove")
                {
                    let od = o.deref(ctx);
                    let is_const_small = od.get_num_operands() >= 3
                        && st
                            .consts
                            .get(od.get_operand(ctx, 2))
                            .and_then(|c| match c {
                                pliron_ir_opt::state::ConstVal::Bits(v) => {
                                    i128::try_from(*v).ok()
                                }
                                _ => None,
                            })
                            .is_some_and(|n| {
                                (0..=small_mem_cap(wasm, st.target.is_x64())).contains(&n)
                            });
                    if !is_const_small {
                        mem_calls += 1;
                        if mem_calls > max_mem {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

impl<'a, 'b> FnLower<'a, 'b> {
    /// Flags for a plain load/store. Non-volatile accesses to invalid memory are UB
    /// (as in LLVM), so at -O they need no trap record and may be removed or reordered.
    /// Volatile accesses carry Cranelift 0.138's real `volatile` memory flag:
    /// the vendored alias analysis treats one as a fence (never forwarded
    /// through, removed or merged), replacing the 0.137-series may-trap hack
    /// — a volatile access still gets no `notrap` on top of that.
    fn plain_mf(&self, op: Ptr<Operation>) -> MemFlagsData {
        if self.st.volatile.contains(op) {
            MemFlagsData::new().with_volatile(true)
        } else if self.st.notrap {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::new()
        }
    }

    fn lower(&mut self, f: Ptr<Operation>) {
        let ctx = self.ctx;
        let region = f.deref(ctx).get_region(ctx, 0);
        let pblocks: Vec<Ptr<BasicBlock>> = region.deref(ctx).collect_vec(ctx);
        for pb in &pblocks {
            let cb = self.b.create_block();
            self.blocks.insert(*pb, cb);
            // Unmapped blocks belong to the outermost region — the function
            // body — anchored at its entry so licm's ancestry walk bottoms
            // out here.
            let r = self
                .st
                .region_blocks
                .get(*pb)
                .copied()
                .unwrap_or(pblocks[0]);
            self.block_region.insert(cb, r);
        }
        let entry = self.blocks[&pblocks[0]];
        self.b.append_block_params_for_function_params(entry);
        if crate::pass_enabled("PLIRON_COLD") {
            for pb in cold_blocks(ctx, self.st, &pblocks) {
                self.b.set_cold_block(self.blocks[&pb]);
            }
        }
        for pb in &pblocks[1..] {
            let args: Vec<Value> = pb.deref(ctx).arguments(ctx).collect();
            for a in args {
                let cb = self.blocks[pb];
                let vs: Vals = leaves(ctx, a.get_type(ctx))
                    .into_iter()
                    .map(|(_, t)| self.b.append_block_param(cb, t))
                    .collect();
                // An inlined call's result (`inline_call`, opt-in
                // `PLIRON_RETNN`): the callee's `nonnull` return leaves.
                if *RETNN
                    && let Some(&mask) = self.st.nnargs.get(a)
                {
                    for (k, &p) in vs.iter().enumerate().take(64) {
                        if mask & (1 << k) != 0 {
                            self.nonnull.insert(p);
                        }
                    }
                }
                // A cloned arg bound to a `noalias readonly` callee param
                // (`inline::frozen_args`): the freeze holds only inside the
                // clone, so seed `noalias`/`deref` — licm's hoists stay
                // inside the region — rather than `frozen`'s function-wide
                // `readonly can_move` load flags.
                if let Some(rs) = self.st.region_frozen.get(a) {
                    for &(sub, bytes, _) in rs {
                        let Some(&v) = vs.get(sub as usize) else {
                            continue;
                        };
                        if pliron_cfg::tracing_on()
                            && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::frozen", "region_frozen seed {v} leaf {sub} bytes {bytes} blk {cb:?}")
                            };
                        }
                        self.noalias.insert(v);
                        self.scoped_na.insert(v);
                        self.deref.insert(v, (bytes, false));
                    }
                }
                // Any `noalias` callee param — the pivot/slice scope split
                // described on `State::region_noalias`.
                if let Some(subs) = self.st.region_noalias.get(a) {
                    for &sub in subs {
                        let Some(&v) = vs.get(sub as usize) else {
                            continue;
                        };
                        if pliron_cfg::tracing_on()
                            && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::frozen", "region_noalias seed {v} leaf {sub} blk {cb:?} pb={:?} a={a:?} nargs={}",
                                    *pb,
                                    pb.deref(ctx).arguments(ctx).count()
                                )
                            };
                        }
                        // `PLIRON_SCOPED_NOALIAS=1`: a param that is not also
                        // `readonly` is written through, and the memory it
                        // points at has a second name, the caller's. As a
                        // `noalias` root it would be a distinct object to
                        // every pass (licm hoisted a load of the caller's
                        // name past the callee's store). It is a scoped
                        // name only: loadfwd makes it a dual-named root
                        // (`loadfwd::ScopedNa`), nobody else sees a root.
                        let readonly = self
                            .st
                            .region_frozen
                            .get(a)
                            .is_some_and(|rs| rs.iter().any(|&(s, _, _)| s == sub));
                        if readonly || !crate::env_is("PLIRON_SCOPED_NOALIAS", "1") {
                            self.noalias.insert(v);
                        }
                        self.scoped_na.insert(v);
                    }
                }
                self.vals.insert(a, vs);
            }
        }
        let pt = self.tcfg.pointer_type();
        let exn = self.b.declare_var(pt);
        self.exn = Some(exn);
        for op in crate::sroa::allocas(ctx, f) {
            let a = op.deref(ctx).get_result(ctx, 0);
            if let Some(&ty) = self.st.promoted.get(a) {
                let lv = self.st.leaves(ctx, ty);
                let vs = lv
                    .iter()
                    .map(|&(_, t)| (self.b.declare_var(t), t))
                    .collect();
                self.vars.insert(a, vs);
            }
        }
        if matches!(pliron_cfg::pgo_knob("PLIRON_MEMFAST_SMALL", "hotloop").unwrap_or("loop"), "loop" | "hotloop") {
            self.cycles = cycle_blocks(ctx, &pblocks);
            static SMALLFN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            let lim = *SMALLFN
                .get_or_init(|| crate::env_get("PLIRON_MEMFAST_SMALLFN").and_then(|s| s.parse().ok()).unwrap_or(0));
            if lim > 0 {
                let is_drop = crate::env_is("PLIRON_MEMFAST_NODROP", "1")
                    && CUR_FN.with(|c| {
                        let s = c.borrow();
                        crate::inline::is_drop_glue_sym(&s) || s.contains("4Drop4drop")
                    });
                if !is_drop {
                    // `PLIRON_MEMFAST_SMALLFN_MAX=<n>` (opt-in, 0 = unlimited):
                    // cap the number of non-cycle runtime-size memcpy/memmove
                    // calls expanded by `small_fn` (e.g. `btree::node::Handle`
                    // has 6-8 per method; single-call sink closures stay on).
                    static SMALLFN_MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
                    let max_mem = *SMALLFN_MAX.get_or_init(|| {
                        crate::env_get("PLIRON_MEMFAST_SMALLFN_MAX")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0)
                    });
                    // `PLIRON_MEMFAST_SMALLFN_WARM=1` (opt-in): exclude cold
                    // blocks (`cold_blocks()`) from the `MEMFAST_SMALLFN` op
                    // budget. Cold blocks already skip runtime-size expansion
                    // under `PLIRON_MEMFAST_NOCOLD`, so counting cold
                    // grow/panic stubs penalizes warm wrappers (e.g.
                    // `Post::serialize` after `Vec::reserve` inlines).
                    self.small_fn = small_fn_budget_ok(
                        ctx,
                        self.st,
                        &pblocks,
                        &self.cycles,
                        |b| self.b.func.layout.is_cold(self.blocks[&b]),
                        lim,
                        max_mem,
                        self.wasm,
                    );
                }
            }
        }
        if self.ltundef && !crate::env_is("PLIRON_LTUNDEF_ALL", "1") {
            self.ltloops = lt_loop_blocks(ctx, self.st, &pblocks, &self.vars);
        } else if self.ltundef {
            self.ltloops = pblocks.iter().copied().collect();
        }
        let params = self.b.block_params(entry).to_vec();
        let mut i = 0;
        let args: Vec<Value> = pblocks[0].deref(ctx).arguments(ctx).collect();
        for arg in args {
            let n = leaves(ctx, arg.get_type(ctx)).len();
            if n == 1
                && let Some(&s) = self.st.frozen.get(arg)
            {
                self.frozen.insert(params[i], s);
            }
            // `noalias` applies to the pointee; for wide refs (`&mut [T]`,
            // `&mut dyn`) the first leaf is the data pointer.
            if n >= 1
                && let Some(&(d, w)) = self.st.noalias.get(arg)
            {
                self.noalias.insert(params[i]);
                self.deref.insert(params[i], (d, w));
            }
            // `nonnull` arg leaves (`&str`/`&T` data ptrs, `Box`, `NonNull`):
            // seed them like `!nonnull` load results so jumpthread's
            // lattice folds the `Option<ptr>` niche selects iterator
            // adapters emit (`Chars`, `slice::Iter`).
            if let Some(&mask) = self.st.nnargs.get(arg) {
                for (k, &p) in params[i..i + n].iter().enumerate() {
                    if mask & (1 << k) != 0 {
                        self.nonnull.insert(p);
                    }
                }
            }
            self.vals.insert(arg, params[i..i + n].into());
            i += n;
        }
        if i < params.len() {
            // Variadic functions carry one extra hidden param (see make_sig).
            self.va_buf = Some(params[i]);
        }
        let (order, live) = rpo_split(ctx, self.st, &pblocks);
        for (k, pb) in order.into_iter().enumerate() {
            self.b.switch_to_block(self.blocks[&pb]);
            // Unreachable blocks may use values from each other in any order
            // (e.g. after inlining into dead code); they never run.
            if k >= live {
                self.b.ins().trap(TrapCode::unwrap_user(1));
                continue;
            }
            if pb == pblocks[0] {
                let z = self.b.ins().iconst(pt, 0);
                self.b.def_var(exn, z);
                if self.eh_data.is_some() {
                    // Resolve the TLS slot once at entry: `tls_value` isn't
                    // CSE-able across calls, and every post-call flag check
                    // would otherwise redo the `_tls_index`/`gs:[0x58]` chain.
                    let v = self.eh_tls_addr();
                    self.eh_tls_v = Some(v);
                }
            }
            self.cconst.clear();
            self.terminated = false;
            let ops: Vec<Ptr<Operation>> = pb.deref(ctx).collect_vec(ctx);
            for op in ops {
                if self.terminated {
                    let d = self.b.create_block();
                    self.b.switch_to_block(d);
                    self.cconst.clear();
                    self.terminated = false;
                }
                self.lower_op(op);
            }
            if !self.terminated {
                self.b.ins().trap(TrapCode::unwrap_user(1));
            }
        }
        if let Some(eject) = self.eject {
            self.b.switch_to_block(eject);
            self.b.set_cold_block(eject);
            let tys: Vec<ClType> = self
                .b
                .func
                .signature
                .returns
                .iter()
                .map(|r| r.value_type)
                .collect();
            let rets: Vec<ir::Value> = tys.into_iter().map(|t| self.iconst_any(t, 0)).collect();
            self.b.ins().return_(&rets);
        }
        self.dbg_value_labels();
        // Sealing creates instructions for one thing only: the zero of a
        // variable that is read on a path with no write.
        let n0 = self.b.func.dfg.num_insts();
        self.b.seal_all_blocks();
        let undef_on = self.st.target.is_x64() && crate::env_is("PLIRON_CLIF_UNDEF", "1");
        let undef_seal = undef_on && crate::env_is("PLIRON_CLIF_UNDEF_SEAL", "1");
        for k in n0..self.b.func.dfg.num_insts() {
            let i = ir::Inst::new(k);
            if undef_seal && self.b.func.layout.inst_block(i).is_some() {
                let op = self.b.func.dfg.insts[i].opcode();
                if matches!(op, ir::Opcode::Iconst | ir::Opcode::F32const | ir::Opcode::F64const)
                    && self.b.func.dfg.inst_results(i).len() == 1
                {
                    let ty = self.b.func.dfg.value_type(self.b.func.dfg.first_result(i));
                    if matches!(
                        ty,
                        clt::I8 | clt::I16 | clt::I32 | clt::I64 | clt::F32 | clt::F64
                    ) {
                        self.b.func.dfg.insts[i] = ir::InstructionData::NullAry {
                            opcode: ir::Opcode::Undef,
                        };
                    }
                }
            }
            self.undef.extend(self.b.func.dfg.inst_results(i).iter().copied());
        }
        // `PLIRON_CLIF_UNDEF=1` (edge-only v1): keep `Opcode::Undef` strictly
        // on `jump`/`brif` destination block-arg edges; materialize `0` for
        // any non-edge operand use (including `brif`'s condition operand).
        if undef_on {
            use cranelift_codegen::cursor::Cursor as _;
            let f = &mut self.b.func;
            let mut new_undef_zeros: Vec<ir::Value> = Vec::new();
            let undef_vals: FxHashSet<ir::Value> = f
                .layout
                .blocks()
                .flat_map(|b| f.layout.block_insts(b))
                .filter(|&i| f.dfg.insts[i].opcode() == ir::Opcode::Undef)
                .map(|i| f.dfg.first_result(i))
                .collect();
            if !undef_vals.is_empty() {
                let mut zero_of: FxHashMap<(ir::Block, ClType), ir::Value> = FxHashMap::default();
                let mut edge_used: FxHashSet<ir::Value> = FxHashSet::default();
                let blocks: Vec<ir::Block> = f.layout.blocks().collect();
                for b in blocks {
                    let insts: Vec<ir::Inst> = f.layout.block_insts(b).collect();
                    for i in insts {
                        let op = f.dfg.insts[i].opcode();
                        if matches!(op, ir::Opcode::Jump | ir::Opcode::Brif) {
                            for bc in f.dfg.insts[i].branch_destination(
                                &f.dfg.jump_tables,
                                &f.dfg.exception_tables,
                            ) {
                                for a in bc.args(&f.dfg.value_lists) {
                                    if let ir::BlockArg::Value(v) = a {
                                        let vr = f.dfg.resolve_aliases(v);
                                        if undef_vals.contains(&vr) {
                                            edge_used.insert(vr);
                                        }
                                    }
                                }
                            }
                        } else {
                            let bargs_len = f.dfg.insts[i]
                                .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                                .iter()
                                .map(|bc| bc.len(&f.dfg.value_lists))
                                .sum::<usize>();
                            if bargs_len > 0 {
                                let mut to_repl: Vec<(usize, ir::Value)> = Vec::new();
                                for (k, bc) in f.dfg.insts[i]
                                    .branch_destination(
                                        &f.dfg.jump_tables,
                                        &f.dfg.exception_tables,
                                    )
                                    .iter()
                                    .enumerate()
                                {
                                    for a in bc.args(&f.dfg.value_lists) {
                                        if let ir::BlockArg::Value(v) = a {
                                            let vr = f.dfg.resolve_aliases(v);
                                            if undef_vals.contains(&vr) {
                                                to_repl.push((k, vr));
                                            }
                                        }
                                    }
                                }
                                if !to_repl.is_empty() {
                                    let mut map: FxHashMap<ir::Value, ir::Value> =
                                        FxHashMap::default();
                                    for &(_, vr) in &to_repl {
                                        if map.contains_key(&vr) {
                                            continue;
                                        }
                                        let ty = f.dfg.value_type(vr);
                                        let z = *zero_of.entry((b, ty)).or_insert_with(|| {
                                            let mut pos =
                                                cranelift_codegen::cursor::FuncCursor::new(f)
                                                    .at_inst(i);
                                            let z = if ty == clt::F32 {
                                                pos.ins().f32const(Ieee32::with_bits(0))
                                            } else if ty == clt::F64 {
                                                pos.ins().f64const(Ieee64::with_bits(0))
                                            } else {
                                                pos.ins().iconst(ty, 0)
                                            };
                                            new_undef_zeros.push(z);
                                            z
                                        });
                                        map.insert(vr, z);
                                    }
                                    let mut full_map: FxHashMap<ir::Value, ir::Value> =
                                        FxHashMap::default();
                                    for bc in f.dfg.insts[i].branch_destination(
                                        &f.dfg.jump_tables,
                                        &f.dfg.exception_tables,
                                    ) {
                                        for a in bc.args(&f.dfg.value_lists) {
                                            if let ir::BlockArg::Value(v) = a {
                                                let vr = f.dfg.resolve_aliases(v);
                                                if let Some(&z) = map.get(&vr) {
                                                    full_map.insert(v, z);
                                                }
                                            }
                                        }
                                    }
                                    let dfg = &mut f.dfg;
                                    for bc in dfg.insts[i].branch_destination_mut(
                                        &mut dfg.jump_tables,
                                        &mut dfg.exception_tables,
                                    ) {
                                        let mut new_args: Vec<ir::BlockArg> = Vec::new();
                                        let mut chg = false;
                                        for a in bc.args(&dfg.value_lists) {
                                            if let ir::BlockArg::Value(v) = a
                                                && let Some(&z) = full_map.get(&v)
                                            {
                                                new_args.push(ir::BlockArg::Value(z));
                                                chg = true;
                                                continue;
                                            }
                                            new_args.push(a);
                                        }
                                        if chg {
                                            bc.clear(&mut dfg.value_lists);
                                            bc.extend(new_args, &mut dfg.value_lists);
                                        }
                                    }
                                }
                            }
                        }
                        // Plain value operands (never includes `BlockCall` args,
                        // so `brif`'s condition and both `branch_icmp` args are
                        // covered).
                        let nargs = f.dfg.inst_args(i).len();
                        let arg_hits: Vec<(usize, ClType)> = f.dfg.inst_args(i)[..nargs]
                            .iter()
                            .enumerate()
                            .filter_map(|(ai, &v)| {
                                let vr = f.dfg.resolve_aliases(v);
                                undef_vals.contains(&vr).then(|| (ai, f.dfg.value_type(vr)))
                            })
                            .collect();
                        for (ai, ty) in arg_hits {
                            let z = *zero_of.entry((b, ty)).or_insert_with(|| {
                                let mut pos =
                                    cranelift_codegen::cursor::FuncCursor::new(f).at_inst(i);
                                let z = if ty == clt::F32 {
                                    pos.ins().f32const(Ieee32::with_bits(0))
                                } else if ty == clt::F64 {
                                    pos.ins().f64const(Ieee64::with_bits(0))
                                } else {
                                    pos.ins().iconst(ty, 0)
                                };
                                new_undef_zeros.push(z);
                                z
                            });
                            f.dfg.inst_args_mut(i)[ai] = z;
                        }
                    }
                }
                // Drop `Opcode::Undef` defs that ended up with no edge uses.
                for uv in undef_vals {
                    if !edge_used.contains(&uv)
                        && let Some(ui) = f.dfg.value_def(uv).inst()
                        && f.layout.inst_block(ui).is_some()
                    {
                        f.layout.remove_inst(ui);
                    }
                }
            }
            self.undef.extend(new_undef_zeros);
        }
    }

    /// `-g` when optimizing: the pieces of keyed variable slot `k` (alloca
    /// `a`) each store into it writes, by (key, offset, leaf size) — what
    /// slotprom labels a promoted field's values with.
    fn dbg_slot_labels(&mut self, a: Value, k: u64) {
        let Some(d) = self.st.dbg.as_deref().filter(|d| d.values && !d.keep_slots) else {
            return;
        };
        let g = (k - 1) as u32;
        let ctx = self.ctx;
        let mut sites: Vec<(i64, Value)> = Vec::new();
        for u in a.uses(ctx) {
            let op = u.user_op();
            if Operation::get_op::<StoreOp>(op, ctx).is_some() && u.find_index(ctx) == 1 {
                sites.push((0, op.deref(ctx).get_operand(ctx, 0)));
            } else if Operation::get_op::<GetElementPtrOp>(op, ctx).is_some()
                && u.find_index(ctx) == 0
                && let Some(off) = pliron_ir_opt::sroa::gep_offset(ctx, self.st, op)
            {
                let r = op.deref(ctx).get_result(ctx, 0);
                for u2 in r.uses(ctx) {
                    let o2 = u2.user_op();
                    if Operation::get_op::<StoreOp>(o2, ctx).is_some() && u2.find_index(ctx) == 1 {
                        sites.push((off, o2.deref(ctx).get_operand(ctx, 0)));
                    }
                }
            }
        }
        let mut pcs = Vec::new();
        let mut tab = d.pieces.lock().unwrap();
        for (off, v) in sites {
            for &(lo, t) in self.st.leaves(ctx, v.get_type(ctx)).iter() {
                let at = off + lo as i64;
                let key = (k, at, t.bytes());
                if at < 0 || self.dbg_slots.contains_key(&key) {
                    continue;
                }
                pcs.clear();
                d.group_pieces(g, at as u64, t.bytes() as u64, &mut pcs);
                let ids: Vec<u32> = pcs.iter().map(|&pc| tab.id(pc)).collect();
                tab.labelled.extend(ids.iter().copied());
                self.dbg_slots.insert(key, ids);
            }
        }
    }

    /// `-g` when optimizing: label each CLIF value whose pliron value holds
    /// variable pieces (`Context::dbg_notes`, see `pliron_ir_opt::dbg::Piece`)
    /// with the piece ids; a multi-leaf value labels each leaf with its
    /// sub-piece. Labels ride along through the CLIF passes and come back
    /// from regalloc as machine-code ranges (`CompiledCode::value_labels_ranges`).
    fn dbg_value_labels(&mut self) {
        let notes = self.ctx.dbg_notes.borrow();
        if notes.is_empty() {
            return;
        }
        let Some(d) = self.st.dbg.as_deref() else {
            return;
        };
        let mut out: Vec<(ir::Value, u32)> = Vec::new();
        let mut tab = d.pieces.lock().unwrap();
        for (v, cvs) in &self.vals {
            let Some(ids) = notes.get(v) else {
                continue;
            };
            if let [cv] = cvs[..] {
                out.extend(ids.iter().map(|&id| (cv, id)));
                continue;
            }
            let lv = self.st.leaves(self.ctx, v.get_type(self.ctx));
            if lv.len() != cvs.len() {
                continue;
            }
            for &id in ids {
                let pc = tab.list[id as usize];
                for (&cv, &(o, t)) in cvs.iter().zip(lv.iter()) {
                    let sz = t.bytes();
                    if o + sz as u64 <= pc.size as u64 {
                        let sub = pliron_ir_opt::dbg::Piece { offset: pc.offset + o as u32, size: sz, ..pc };
                        out.push((cv, tab.id(sub)));
                    }
                }
            }
        }
        tab.labelled.extend(out.iter().map(|&(_, l)| l));
        drop(tab);
        drop(notes);
        if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::dbg", tracing::Level::DEBUG) {
            let tab = d.pieces.lock().unwrap();
            let names: Vec<String> = out
                .iter()
                .map(|&(v, l)| {
                    let pc = tab.list[l as usize];
                    format!("{v}={}[{}+{}]", d.vars[pc.var as usize].name, pc.offset, pc.size)
                })
                .collect();
            let fname = CUR_FN.with(|c| c.borrow().clone());
            tracing::debug!(target: "pliron::dbg", "{fname}: value labels {}", names.join(" "));
        }
        dbg_label(&mut self.b.func.dfg, &out);
    }

    /// Address of `__pliron_eh`, the TLS slot driving emulated EH on COFF:
    /// `{ flag: i32, _pad: i32, exn: ptr, buf: [u8; 32] }` (defined by the
    /// allocator module; see `codegen_allocator` in lib.rs). On wasm the
    /// slot is a plain data symbol the linker synthesizes —
    /// `{ flag: i32, exn: ptr }` — reached via `symbol_value` instead.
    /// Entry-block-only — see `eh_tls_v`; all post-entry users read the
    /// hoisted address.
    fn eh_tls_addr(&mut self) -> ir::Value {
        let id = self.eh_data.expect("emulated EH without __pliron_eh");
        let gv = *self
            .gvs
            .entry(id)
            .or_insert_with(|| self.m.declare_data_in_func(id, self.b.func));
        if self.wasm {
            self.b.ins().symbol_value(self.tcfg.pointer_type(), gv)
        } else {
            self.b.ins().tls_value(self.tcfg.pointer_type(), gv)
        }
    }

    fn eh_tls(&mut self) -> ir::Value {
        self.eh_tls_v.expect("eh_tls used outside entry block")
    }

    /// After a possibly-throwing call, `__pliron_eh.flag != 0` means a
    /// "throw" is in flight: branch to the `catch` funclet block for an
    /// invoke, or to the shared early-return block to keep propagating.
    // r[impl native.win.emulated]
    // r[impl wasm.eh.check]
    fn eh_check(&mut self, catch: Option<Ptr<BasicBlock>>) {
        let tls = self.eh_tls();
        // `trusted` (notrap+aligned): the slot is an always-live global,
        // and a check folded to a same-`return` branch (`commonret`)
        // leaves the load dead — it must be removable.
        let f = self.b.ins().load(clt::I32, MemFlagsData::trusted(), tls, 0);
        let cont = self.b.create_block();
        let bad = match catch {
            Some(pb) => self.blocks[&pb],
            None => *self.eject.get_or_insert_with(|| self.b.create_block()),
        };
        self.b.ins().brif(f, bad, &[], cont, &[]);
        self.b.switch_to_block(cont);
        self.cconst.clear();
    }

    /// `PLIRON_SEH` (default on for COFF unwind; `=0` for emulated TLS EH,
    /// docs/seh-design.md): invokes are real `try_call`s that
    /// `__pliron_seh_personality` claims through the `.xdata` scope table,
    /// and throws are real `_CxxThrowException`s; the TLS slot only carries
    /// what the personality stashed (`pliron.eh.exn` at +8, the copied
    /// `Exception` at +16, its ThrowInfo at `SEH_TI`).
    fn seh(&self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::pass_enabled("PLIRON_SEH"));
        self.eh_data.is_some() && !self.wasm && *ON
    }

    /// `PLIRON_SEH`: rethrow `exn` for real, with the ThrowInfo the
    /// personality stashed, so outer frames (stock std's included) see it.
    fn seh_rethrow(&mut self, exn: ir::Value) {
        let pt = self.tcfg.pointer_type();
        let tls = self.eh_tls();
        let ti = self.b.ins().load(pt, MemFlagsData::new(), tls, crate::eh::SEH_TI);
        self.libcall("_CxxThrowException", &[pt, pt], &[], &[exn, ti]);
        self.b.ins().trap(TrapCode::unwrap_user(1));
        self.terminated = true;
    }

    /// Emulated throw: set `__pliron_eh.flag` and unwind by early-return.
    /// Callers that change the exception in flight store to `tls + 8` first.
    fn eh_raise(&mut self) {
        let tls = self.eh_tls();
        let one = self.b.ins().iconst(clt::I32, 1);
        self.b.ins().store(MemFlagsData::new(), one, tls, 0);
        let eject = *self.eject.get_or_insert_with(|| self.b.create_block());
        self.b.ins().jump(eject, &[]);
        self.terminated = true;
    }

    /// Cranelift x64 has no f16/f128 `fneg`; flip the sign bit instead.
    fn fneg(&mut self, x: ir::Value) -> ir::Value {
        let t = self.b.func.dfg.value_type(x);
        let mf = MemFlagsData::new();
        if t == clt::F16 {
            let i = self.b.ins().bitcast(clt::I16, mf, x);
            let r = self.b.ins().bxor_imm_u(i, 0x8000);
            self.b.ins().bitcast(t, mf, r)
        } else if t == clt::F128 {
            let i = self.b.ins().bitcast(clt::I128, mf, x);
            let (lo, hi) = self.b.ins().isplit(i);
            let hi = self.b.ins().bxor_imm_s(hi, i64::MIN);
            let r = self.b.ins().iconcat(lo, hi);
            self.b.ins().bitcast(t, mf, r)
        } else {
            self.b.ins().fneg(x)
        }
    }

    /// f16/f128 have no native `fabs`; clear the top bit of the bit pattern.
    fn fabs_wide(&mut self, x: ir::Value) -> ir::Value {
        let t = self.b.func.dfg.value_type(x);
        let mf = MemFlagsData::new();
        if t == clt::F16 {
            let i = self.b.ins().bitcast(clt::I16, mf, x);
            let r = self.b.ins().band_imm_u(i, 0x7fff);
            self.b.ins().bitcast(t, mf, r)
        } else {
            let i = self.b.ins().bitcast(clt::I128, mf, x);
            let (lo, hi) = self.b.ins().isplit(i);
            let hi = self.b.ins().band_imm_s(hi, i64::MAX);
            let r = self.b.ins().iconcat(lo, hi);
            self.b.ins().bitcast(t, mf, r)
        }
    }

    /// f16/f128 have no native `fcopysign`; move `b`'s sign bit onto `a`.
    fn fcopysign_wide(&mut self, a: ir::Value, b: ir::Value) -> ir::Value {
        let t = self.b.func.dfg.value_type(a);
        let mf = MemFlagsData::new();
        if t == clt::F16 {
            let i = self.b.ins().bitcast(clt::I16, mf, a);
            let j = self.b.ins().bitcast(clt::I16, mf, b);
            let v = self.b.ins().band_imm_u(i, 0x7fff);
            let s = self.b.ins().band_imm_u(j, 0x8000);
            let r = self.b.ins().bor(v, s);
            self.b.ins().bitcast(t, mf, r)
        } else {
            let i = self.b.ins().bitcast(clt::I128, mf, a);
            let (lo, hi) = self.b.ins().isplit(i);
            let hi = self.b.ins().band_imm_s(hi, i64::MAX);
            let j = self.b.ins().bitcast(clt::I128, mf, b);
            let (_, jhi) = self.b.ins().isplit(j);
            let jhi = self.b.ins().band_imm_s(jhi, i64::MIN);
            let hi = self.b.ins().bor(hi, jhi);
            let r = self.b.ins().iconcat(lo, hi);
            self.b.ins().bitcast(t, mf, r)
        }
    }

    fn ty_leaves(&self, t: TypeHandle) -> std::sync::Arc<Vec<(u64, ClType)>> {
        self.st.leaves(self.ctx, t)
    }

    fn get(&mut self, v: Value) -> Vals {
        if let Some(x) = self.vals.get(&v) {
            return x.clone();
        }
        if let Some(x) = self.cconst.get(&v) {
            return x.clone();
        }
        let Some(cv) = self.st.consts.get(v).cloned() else {
            let why = match v.defining_op() {
                Some(op) => {
                    let blk = op.deref(self.ctx).get_parent_block();
                    format!(
                        "defined by `{}` in block {:?} (known block: {})",
                        Operation::get_opid(op, self.ctx),
                        blk,
                        blk.is_some_and(|b| self.blocks.contains_key(&b))
                    )
                }
                None => "a block argument".to_string(),
            };
            let f = CUR_FN.with(|c| c.borrow().clone());
            panic!("value used before its definition was lowered in {f}: {why}");
        };
        let r = self.mat(v.get_type(self.ctx), cv);
        self.cconst.insert(v, r.clone());
        r
    }

    fn block_args(&mut self, vs: &[Value]) -> Vec<ir::BlockArg> {
        vs.iter()
            .flat_map(|v| self.get(*v))
            .map(ir::BlockArg::Value)
            .collect()
    }

    /// One `br_table` over `[min, max]` (holes go to `d`) when the cases are
    /// at least 10% dense (LLVM's `-O` jump-table density). Cranelift's
    /// `Switch` splits on every hole and binary-searches between the runs.
    // r[impl clif.lower.switch]
    fn dense_switch(
        &mut self,
        x: ir::Value,
        vals: &[(u128, Block)],
        d: Block,
        dead_default: bool,
    ) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| crate::pass_enabled("PLIRON_SWITCH_DENSE"));
        let ty = self.b.func.dfg.value_type(x);
        if !*ON || vals.len() < 4 || ty.bits() > 64 {
            return false;
        }
        let lo = vals.iter().map(|v| v.0).min().unwrap();
        let hi = vals.iter().map(|v| v.0).max().unwrap();
        let span = hi - lo + 1;
        if span > 4096 || span > vals.len() as u128 * 10 {
            return false;
        }
        // A default that can't happen (enum discriminants), `PLIRON_SWITCH_RAW`:
        // dispatch on the raw tag, with no mask and no out-of-range branch
        // before narrowing (out-of-range is UB). The fact lives on the switch:
        // its default is the `unreachable` trap block (with
        // `PLIRON_SWITCH_KEEPDEAD`, unreach keeps it and vendored Cranelift
        // drops the `br_table` bounds clamp). A mask value instead
        // outlived the table: `brchain` turned it into a compare cascade, and
        // each cascade block rematerialized the `and` (regex `cached_state`).
        static RAW: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_RAW", "1"));
        if dead_default && *RAW {
            let mut idx = if lo == 0 {
                x
            } else {
                self.b.ins().iadd_imm_s(x, (lo as i64).wrapping_neg())
            };
            if ty.bits() > 32 {
                idx = self.b.ins().ireduce(clt::I32, idx);
            } else if ty.bits() < 32 {
                idx = self.b.ins().uextend(clt::I32, idx);
            }
            let mut table = vec![d; span as usize];
            for &(v, b) in vals {
                table[(v - lo) as usize] = b;
            }
            let pool = &mut self.b.func.dfg.value_lists;
            let def = ir::BlockCall::new(d, std::iter::empty(), pool);
            let entries: Vec<ir::BlockCall> = table
                .iter()
                .map(|&b| ir::BlockCall::new(b, std::iter::empty(), pool))
                .collect();
            let jt = self
                .b
                .create_jump_table(ir::JumpTableData::new(def, &entries));
            self.b.ins().br_table(idx, jt);
            return true;
        }
        // Older encoding of the same fact: pad the table to a power of two
        // and mask the index, so x64 Cranelift needs no bounds clamp.
        static MASK: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| crate::pass_enabled("PLIRON_SWITCH_MASK"));
        if dead_default && *MASK {
            let p = span.next_power_of_two();
            let mut idx = if lo == 0 {
                x
            } else {
                self.b.ins().iadd_imm_s(x, (lo as i64).wrapping_neg())
            };
            if ty.bits() > 32 {
                idx = self.b.ins().ireduce(clt::I32, idx);
            } else if ty.bits() < 32 {
                idx = self.b.ins().uextend(clt::I32, idx);
            }
            let idx = self.b.ins().band_imm_u(idx, (p - 1) as i64);
            let mut table = vec![d; p as usize];
            for &(v, b) in vals {
                table[(v - lo) as usize] = b;
            }
            let pool = &mut self.b.func.dfg.value_lists;
            let def = ir::BlockCall::new(d, std::iter::empty(), pool);
            let entries: Vec<ir::BlockCall> = table
                .iter()
                .map(|&b| ir::BlockCall::new(b, std::iter::empty(), pool))
                .collect();
            let jt = self
                .b
                .create_jump_table(ir::JumpTableData::new(def, &entries));
            self.b.ins().br_table(idx, jt);
            return true;
        }
        let mut idx = if lo == 0 {
            x
        } else {
            self.b.ins().iadd_imm_s(x, (lo as i64).wrapping_neg())
        };
        if ty.bits() > 32 {
            let ok = self.b.create_block();
            let oob = self
                .b
                .ins()
                .icmp_imm_u(IntCC::UnsignedGreaterThan, idx, (span - 1) as i64);
            self.b.ins().brif(oob, d, &[], ok, &[]);
            self.b.switch_to_block(ok);
            idx = self.b.ins().ireduce(clt::I32, idx);
        } else if ty.bits() < 32 {
            idx = self.b.ins().uextend(clt::I32, idx);
        }
        let mut table = vec![d; span as usize];
        for &(v, b) in vals {
            table[(v - lo) as usize] = b;
        }
        let pool = &mut self.b.func.dfg.value_lists;
        let def = ir::BlockCall::new(d, std::iter::empty(), pool);
        let entries: Vec<ir::BlockCall> = table
            .iter()
            .map(|&b| ir::BlockCall::new(b, std::iter::empty(), pool))
            .collect();
        let jt = self
            .b
            .create_jump_table(ir::JumpTableData::new(def, &entries));
        self.b.ins().br_table(idx, jt);
        true
    }

    /// GCC-style switch clustering (`docs` / xoranth.net/gcc-switch):
    /// bit-test packs, density jump tables (with outlier peel via DP),
    /// then a balanced decision tree of leftover ranges.
    /// `PLIRON_SWITCH_GCC=3`: as unset on wasm; on native, enum matches
    /// (dead default) of more than four cases, uncapped, tables from
    /// `PLIRON_SWITCH_JT_MIN` (default 8) ranges.
    /// Unset is on for wasm and off for native (`PLIRON_SWITCH_GCC=1`
    /// forces on, `=0` off). Wasm `parse_only` needs the sign split
    /// (`byte < '+'`) together with `WBRIF` to land at or under LLVM;
    /// the same tree stores a searcher cursor on every byte of
    /// `split_whitespace`, so native stays opt-in. Only switches
    /// with at most `PLIRON_SWITCH_GCC_MAX` cases (default 2) are
    /// clustered: that is the `'+'`/`'-'` split, and not the
    /// 4-case `c >> 8` bucket switch in
    /// `CharPredicateSearcher<IsWhitespace>::next_match`, whose
    /// tree is what stores the cursor. `=0` clusters every switch.
    /// `PLIRON_SWITCH_JT_RATIO` (default 8) and `PLIRON_SWITCH_JT_MIN`
    /// (default 4 wasm / 5 native) tune tables.
    fn gcc_switch(
        &mut self,
        x: ir::Value,
        vals: &[(u128, Block)],
        d: Block,
        dead_default: bool,
    ) -> bool {
        // 0 off, 1 on, 2 wasm only, 3 wasm and, on native, switches whose
        // default cannot happen (enum matches: regex's DFA `match inst`, whose
        // arms later passes know through the `brif` edges a table hides).
        static MODE: std::sync::LazyLock<u8> = std::sync::LazyLock::new(|| {
            match pliron_cfg::env_get("PLIRON_SWITCH_GCC") {
                Some("0") => 0,
                Some("1") => 1,
                Some("3") => 3,
                _ => 2,
            }
        });
        let on = match *MODE {
            0 => false,
            1 => true,
            // Four cases or fewer: `small_switch`'s chain drops the last
            // test of a dead default (lol_html's `track_start_tag`).
            3 => self.wasm || (dead_default && vals.len() > 4),
            _ => self.wasm,
        };
        let ty = self.b.func.dfg.value_type(x);
        if !on || vals.is_empty() || ty.bits() > 64 {
            return false;
        }
        static RATIO: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
            pliron_cfg::env_get("PLIRON_SWITCH_JT_RATIO")
                .and_then(|s| s.parse().ok())
                .unwrap_or(8)
        });
        static JT_MIN_N: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
            pliron_cfg::env_get("PLIRON_SWITCH_JT_MIN")
                .and_then(|s| s.parse().ok())
                .unwrap_or(5)
        });
        // Mode 3's native enum matches: no `GCC_MAX` cap. aarch64 keeps
        // tables at 8 ranges (regex's 9-variant NFA `match inst` has 6:
        // a tree; LLVM's aarch64 minimum is 13, which cost serde_json's
        // 8-case escape match and pulldown-cmark's `item_to_event`). x64's
        // indirect-branch dispatch is cheaper than a six-leaf compare tree
        // for the same dense enum shape, so its default is 6 ranges.
        let native_dd = !self.wasm && *MODE == 3;
        let jt_min = if self.wasm {
            pliron_cfg::env_get("PLIRON_SWITCH_JT_MIN")
                .and_then(|s| s.parse().ok())
                .unwrap_or(4)
        } else if native_dd {
            pliron_cfg::env_get("PLIRON_SWITCH_JT_MIN")
                .and_then(|s| s.parse().ok())
                .unwrap_or(if self.st.target.is_x64() { 6 } else { 8 })
        } else {
            *JT_MIN_N
        };
        let bits = ty.bits();
        let mask = if bits >= 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let pairs: Vec<(u64, Block)> = vals
            .iter()
            .map(|&(v, b)| (v as u64 & mask, b))
            .collect();
        // Two cases is the `from_str` sign split (`'+'` / `'-'`).
        // The whitespace searcher's bucket switch is four cases
        // (`c >> 8` against 0/22/32/48); clustering that tree stores
        // the cursor on every byte. `PLIRON_SWITCH_GCC_MAX=0` lifts
        // the cap.
        static MAX: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
            match pliron_cfg::env_get("PLIRON_SWITCH_GCC_MAX") {
                Some("0") => usize::MAX,
                Some(s) => s.parse().unwrap_or(2),
                None => 2,
            }
        });
        if !native_dd && pairs.len() > *MAX {
            return false;
        }
        let clusters = crate::switch_gcc::clusterize(&pairs, *RATIO, jt_min);
        self.emit_gcc_clusters(x, &clusters, 0, clusters.len(), d, dead_default);
        true
    }

    fn emit_gcc_clusters(
        &mut self,
        x: ir::Value,
        clusters: &[crate::switch_gcc::Cluster<Block>],
        start: usize,
        end: usize,
        d: Block,
        dead_default: bool,
    ) {
        use crate::switch_gcc::{cluster_hi, cluster_weight};
        let n = end.saturating_sub(start);
        if n == 0 {
            self.b.ins().jump(d, &[]);
            return;
        }
        if n == 1 {
            self.emit_gcc_cluster(x, &clusters[start], d, dead_default);
            return;
        }
        let total: u64 = clusters[start..end].iter().map(cluster_weight).sum();
        let mut acc = 0u64;
        let mut mid = start + 1;
        for i in start..end - 1 {
            acc = acc.saturating_add(cluster_weight(&clusters[i]));
            mid = i + 1;
            if acc.saturating_mul(2) >= total {
                break;
            }
        }
        let pivot = cluster_hi(&clusters[mid - 1]);
        let left = self.b.create_block();
        let right = self.b.create_block();
        let c = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, x, pivot as i64);
        self.b.ins().brif(c, left, &[], right, &[]);
        self.b.seal_block(left);
        self.b.switch_to_block(left);
        self.emit_gcc_clusters(x, clusters, start, mid, d, dead_default);
        self.b.seal_block(right);
        self.b.switch_to_block(right);
        self.emit_gcc_clusters(x, clusters, mid, end, d, dead_default);
    }

    fn emit_gcc_cluster(
        &mut self,
        x: ir::Value,
        cluster: &crate::switch_gcc::Cluster<Block>,
        d: Block,
        dead_default: bool,
    ) {
        use crate::switch_gcc::{Cluster, Range};
        match cluster {
            Cluster::Leaf(Range { lo, hi, dest }) => {
                if lo == hi {
                    let c = self.b.ins().icmp_imm_u(IntCC::Equal, x, *lo as i64);
                    self.b.ins().brif(c, *dest, &[], d, &[]);
                } else {
                    let off = self.b.ins().iadd_imm_s(x, (*lo as i64).wrapping_neg());
                    let c = self.b.ins().icmp_imm_u(
                        IntCC::UnsignedLessThanOrEqual,
                        off,
                        (*hi - *lo) as i64,
                    );
                    self.b.ins().brif(c, *dest, &[], d, &[]);
                }
            }
            Cluster::JumpTable { lo, hi, slots } => {
                let span = (*hi - *lo + 1) as usize;
                let ty = self.b.func.dfg.value_type(x);
                let mut idx = if *lo == 0 {
                    x
                } else {
                    self.b.ins().iadd_imm_s(x, (*lo as i64).wrapping_neg())
                };
                static RAW: std::sync::LazyLock<bool> =
                    std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_RAW", "1"));
                // Match `dense_switch`: explicit oob only when narrowing
                // from >32 bits (Cranelift clamps `br_table` on i32).
                // `SWITCH_RAW` + dead default skips the clamp entirely.
                let skip_oob = dead_default && *RAW;
                if ty.bits() > 32 {
                    if !skip_oob {
                        let ok = self.b.create_block();
                        let oob = self.b.ins().icmp_imm_u(
                            IntCC::UnsignedGreaterThan,
                            idx,
                            (span as u64 - 1) as i64,
                        );
                        self.b.ins().brif(oob, d, &[], ok, &[]);
                        self.b.seal_block(ok);
                        self.b.switch_to_block(ok);
                    }
                    idx = self.b.ins().ireduce(clt::I32, idx);
                } else if ty.bits() < 32 {
                    idx = self.b.ins().uextend(clt::I32, idx);
                }
                let mut table = vec![d; span];
                for (i, s) in slots.iter().enumerate() {
                    if let Some(b) = *s {
                        table[i] = b;
                    }
                }
                let pool = &mut self.b.func.dfg.value_lists;
                let def = ir::BlockCall::new(d, std::iter::empty(), pool);
                let entries: Vec<ir::BlockCall> = table
                    .iter()
                    .map(|&b| ir::BlockCall::new(b, std::iter::empty(), pool))
                    .collect();
                let jt = self
                    .b
                    .create_jump_table(ir::JumpTableData::new(def, &entries));
                self.b.ins().br_table(idx, jt);
            }
            Cluster::BitTest { lo, hi, edges } => {
                let ty = self.b.func.dfg.value_type(x);
                // LLVM's bit tests (`PLIRON_SWITCH_BT_OLD=1`: the first
                // form, `(1 << off) & mask != 0` per edge): a cluster below
                // 64 tests `x` itself (no subtract), a one-case edge is an
                // equality compare, and the others `(mask >> off) & 1`,
                // which aarch64 lowers to `lsr; tbnz`.
                static OLD: std::sync::LazyLock<bool> =
                    std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_BT_OLD", "1"));
                let base = if !*OLD && *hi < 64 { 0 } else { *lo };
                let shift = |m: u64| if base == *lo { m } else { m << (*lo - base) };
                let mut off = if base == 0 {
                    x
                } else {
                    self.b.ins().iadd_imm_s(x, (base as i64).wrapping_neg())
                };
                if ty.bits() < 64 {
                    off = self.b.ins().uextend(clt::I64, off);
                }
                let ok = self.b.create_block();
                let oob = self.b.ins().icmp_imm_u(
                    IntCC::UnsignedGreaterThan,
                    off,
                    (*hi - base) as i64,
                );
                self.b.ins().brif(oob, d, &[], ok, &[]);
                self.b.seal_block(ok);
                self.b.switch_to_block(ok);
                let one = if *OLD { Some(self.b.ins().iconst(clt::I64, 1)) } else { None };
                let sh = one.map(|one| self.b.ins().ishl(one, off));
                let n = edges.len();
                for (i, &(mask, dest)) in edges.iter().enumerate() {
                    let mask = shift(mask);
                    let c = if let Some(sh) = sh {
                        // Bit-test masks span < 64; bit 63 may be set.
                        let m = self.b.ins().iconst(clt::I64, mask as i64);
                        let bit = self.b.ins().band(sh, m);
                        self.b.ins().icmp_imm_u(IntCC::NotEqual, bit, 0)
                    } else if mask.count_ones() == 1 {
                        self.b.ins().icmp_imm_u(IntCC::Equal, off, i64::from(mask.trailing_zeros()))
                    } else {
                        let m = self.b.ins().iconst(clt::I64, mask as i64);
                        let s = self.b.ins().ushr(m, off);
                        self.b.ins().band_imm_u(s, 1)
                    };
                    if i + 1 == n {
                        self.b.ins().brif(c, dest, &[], d, &[]);
                    } else {
                        let next = self.b.create_block();
                        self.b.ins().brif(c, dest, &[], next, &[]);
                        self.b.seal_block(next);
                        self.b.switch_to_block(next);
                    }
                }
            }
        }
    }

    /// `PLIRON_SWITCH_BITTEST=1` (opt-in, native, non-dead-default): emit a
    /// single-word bitmask test (+ up to 2 compares) ahead of `dense_switch`
    /// when the entire switch collapses into one profitable `BitTest` cluster
    /// (`span < 64`, `<= 3` distinct targets). Reuses `switch_gcc` without
    /// enabling full `PLIRON_SWITCH_GCC=1` clustering on unrelated switches.
    fn bittest_switch(
        &mut self,
        x: ir::Value,
        vals: &[(u128, Block)],
        d: Block,
        dead_default: bool,
    ) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_BITTEST", "1"));
        let ty = self.b.func.dfg.value_type(x);
        if !*ON || self.wasm || dead_default || vals.len() < 4 || ty.bits() > 64 {
            return false;
        }
        let bits = ty.bits();
        let mask = if bits >= 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let pairs: Vec<(u64, Block)> = vals
            .iter()
            .map(|&(v, b)| (v as u64 & mask, b))
            .collect();
        let Some(cluster) = crate::switch_gcc::single_bit_test(&pairs) else {
            return false;
        };
        self.emit_gcc_cluster(x, &cluster, d, dead_default);
        true
    }

    /// `PLIRON_SWITCH_CHAIN`: a switch with at most four cases becomes a
    /// compare chain on `x` itself, with consecutive values that share a
    /// target tested as one range (`x - lo <=u hi - lo`). Cranelift's
    /// `Switch` turns every contiguous run into a guarded `br_table` on
    /// `ireduce(x - lo)` (`x >= lo`, `x - lo <= u32::MAX`). brchain then
    /// cascaded the table on that derived index, so the case values never
    /// reached `x`: regex-syntax's `from_encoded_range` (`match len { 2 |
    /// 3 | 4 }`) kept its `start[2]`/`start[3]` bounds checks in the
    /// `len == 4` arm. A dead default drops the last test: its block takes
    /// the final else edge.
    fn small_switch(
        &mut self,
        x: ir::Value,
        vals: &[(u128, Block)],
        d: Block,
        dead_default: bool,
    ) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_CHAIN", "1"));
        let ty = self.b.func.dfg.value_type(x);
        // Wasm: keep `dense_switch`/`br_table` for length/`match` (LLVM's
        // from_str shape). Compare chains here get ifconv'd into
        // speculated digit unrolls (parse_only: 7→45 `i32.mul`).
        if self.wasm || !*ON || vals.is_empty() || vals.len() > 4 || ty.bits() > 64 {
            return false;
        }
        let mask = if ty.bits() >= 64 { u64::MAX } else { (1u64 << ty.bits()) - 1 };
        let mut sorted: Vec<(u64, Block)> = vals.iter().map(|&(v, b)| (v as u64 & mask, b)).collect();
        sorted.sort_by_key(|p| p.0);
        // (lo, hi, target) runs.
        let mut runs: Vec<(u64, u64, Block)> = Vec::new();
        for (v, b) in sorted {
            match runs.last_mut() {
                Some(r) if r.2 == b && r.1.checked_add(1) == Some(v) => r.1 = v,
                _ => runs.push((v, v, b)),
            }
        }
        let n = runs.len();
        for (i, &(lo, hi, b)) in runs.iter().enumerate() {
            if dead_default && i + 1 == n {
                self.b.ins().jump(b, &[]);
                break;
            }
            let c = if lo == hi {
                self.b.ins().icmp_imm_u(IntCC::Equal, x, lo as i64)
            } else {
                let off = self.b.ins().iadd_imm_s(x, (lo as i64).wrapping_neg());
                self.b
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, off, (hi - lo) as i64)
            };
            if i + 1 == n {
                self.b.ins().brif(c, b, &[], d, &[]);
            } else {
                let next = self.b.create_block();
                self.b.ins().brif(c, b, &[], next, &[]);
                self.b.seal_block(next);
                self.b.switch_to_block(next);
            }
        }
        true
    }

    fn get1(&mut self, v: Value) -> ir::Value {
        let x = self.get(v);
        assert_eq!(x.len(), 1, "expected a scalar");
        x[0]
    }

    /// An i128 shift by a constant amount, as 64-bit halves (`kind`: 0 shl,
    /// 1 lshr, 2 ashr). rustc's i128 shift amount is itself an i128, which
    /// reaches Cranelift as `uextend.i128 (iconst)`: the backends only fold
    /// a plain `iconst` amount, so `(x as u128 * y as u128) >> 64` lowered
    /// as a generic 128-bit variable shift (nine instructions on aarch64
    /// where the high half is one register; num-bigint-dig's Montgomery
    /// loop). Out-of-range amounts (poison) keep the generic path.
    /// `PLIRON_SHIFT128K=0` disables.
    // r[impl clif.lower.simdshift]
    /// A shift of native vector leaves (`src/simd.rs` emits these for
    /// `simd_shl`/`simd_shr`). Cranelift shifts a vector by one scalar, so a
    /// splat amount (`pliron.vsplat`, or a constant with equal lanes) passes
    /// its lane; any other amount shifts lane by lane.
    /// The lane of a CLIF vector that is a `splat` or a `vconst` with equal
    /// lanes, as a scalar of `lane_ty`.
    fn clif_splat(&mut self, y: ir::Value, lane_ty: ir::Type) -> Option<ir::Value> {
        let dfg = &self.b.func.dfg;
        let i = dfg.value_def(dfg.resolve_aliases(y)).inst()?;
        match dfg.insts[i] {
            ir::InstructionData::Unary { opcode: ir::Opcode::Splat, arg } => Some(arg),
            // portable-simd masks the amount to the lane width
            // (`rhs & splat(BITS - 1)`).
            ir::InstructionData::Binary { opcode: ir::Opcode::Band, args: [p, q] } => {
                let a = self.clif_splat(p, lane_ty)?;
                let b = self.clif_splat(q, lane_ty)?;
                Some(self.b.ins().band(a, b))
            }
            ir::InstructionData::UnaryConst { opcode: ir::Opcode::Vconst, constant_handle } => {
                let b = dfg.constants.get(constant_handle).as_slice().to_vec();
                let w = lane_ty.bytes() as usize;
                if w == 0 || w > 8 || b.len() % w != 0 {
                    return None;
                }
                let lane = |k: usize| b[k * w..(k + 1) * w].iter().rev().fold(0u64, |a, &x| a << 8 | x as u64);
                let first = lane(0);
                (1..b.len() / w)
                    .all(|k| lane(k) == first)
                    .then(|| self.b.ins().iconst(lane_ty.as_int(), first as i64))
            }
            _ => None,
        }
    }

    fn shift_vec(&mut self, op: Ptr<Operation>, opnds: &[Value], kind: u8) -> bool {
        let x = self.get(opnds[0]);
        if x.is_empty() || !x.iter().all(|&v| self.b.func.dfg.value_type(v).is_vector()) {
            return false;
        }
        let ins = |b: &mut FunctionBuilder, x: ir::Value, k: ir::Value| match kind {
            0 => b.ins().ishl(x, k),
            1 => b.ins().ushr(x, k),
            _ => b.ins().sshr(x, k),
        };
        let lane_ty = self.b.func.dfg.value_type(x[0]).lane_type();
        let splat = match opnds[1].defining_op() {
            Some(d) if self.st.intrinsics.get(d).map(|s| s.as_str()) == Some("pliron.vsplat") => {
                Some(self.get1(d.deref(self.ctx).get_operand(self.ctx, 0)))
            }
            _ => match self.st.consts.get(opnds[1]) {
                Some(ConstVal::Agg(es)) => {
                    let bits: Vec<_> = es.iter().map(|&e| self.const_bits(e, 0).map(|b| b.0)).collect();
                    match bits.first() {
                        Some(Some(k)) if bits.iter().all(|b| *b == Some(*k)) => {
                            Some(self.b.ins().iconst(lane_ty, *k as i64))
                        }
                        _ => None,
                    }
                }
                // Any other constant (`ConstVal::Bytes` from a MIR-folded
                // `Simd::splat`) or a splat: read the lowered value.
                _ => self.get(opnds[1]).first().and_then(|&y| self.clif_splat(y, lane_ty)),
            },
        };
        let r: Vals = match splat {
            Some(k) => x.iter().map(|&v| ins(&mut self.b, v, k)).collect(),
            None => {
                let y = self.get(opnds[1]);
                x.iter()
                    .zip(y.iter())
                    .map(|(&xv, &yv)| {
                        let t = self.b.func.dfg.value_type(xv);
                        let mut acc = xv;
                        for l in 0..t.lane_count() as u8 {
                            let a = self.b.ins().extractlane(xv, l);
                            let k = self.b.ins().extractlane(yv, l);
                            let e = ins(&mut self.b, a, k);
                            acc = self.b.ins().insertlane(acc, e, l);
                        }
                        acc
                    })
                    .collect()
            }
        };
        self.set(op, r);
        true
    }

    // r[impl clif.lower.shift128k]
    fn shift_i128_const(&mut self, op: Ptr<Operation>, opnds: &[Value], kind: u8) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| crate::pass_enabled("PLIRON_SHIFT128K")) {
            return false;
        }
        let Some(k) = self.const_int(opnds[1]).filter(|&k| (0..128).contains(&k)) else {
            return false;
        };
        let x = self.get(opnds[0]);
        if x.len() != 1 || self.b.func.dfg.value_type(x[0]) != clt::I128 {
            return false;
        }
        let k = k as i64;
        let (lo, hi) = self.b.ins().isplit(x[0]);
        let (rlo, rhi) = match (kind, k) {
            (_, 0) => (lo, hi),
            (0, 1..=63) => {
                let a = self.b.ins().ishl_imm(hi, k);
                let c = self.b.ins().ushr_imm(lo, 64 - k);
                let h = self.b.ins().bor(a, c);
                (self.b.ins().ishl_imm(lo, k), h)
            }
            (0, _) => {
                let h = if k == 64 { lo } else { self.b.ins().ishl_imm(lo, k - 64) };
                (self.b.ins().iconst(clt::I64, 0), h)
            }
            (_, 1..=63) => {
                let a = self.b.ins().ushr_imm(lo, k);
                let c = self.b.ins().ishl_imm(hi, 64 - k);
                let l = self.b.ins().bor(a, c);
                let h = if kind == 1 { self.b.ins().ushr_imm(hi, k) } else { self.b.ins().sshr_imm(hi, k) };
                (l, h)
            }
            (1, _) => {
                let l = if k == 64 { hi } else { self.b.ins().ushr_imm(hi, k - 64) };
                (l, self.b.ins().iconst(clt::I64, 0))
            }
            _ => {
                let l = if k == 64 { hi } else { self.b.ins().sshr_imm(hi, k - 64) };
                (l, self.b.ins().sshr_imm(hi, 63))
            }
        };
        let r = self.b.ins().iconcat(rlo, rhi);
        self.set1(op, r);
        true
    }

    fn const_int(&self, v: Value) -> Option<i128> {
        let (b, w) = self.const_bits(v, 0)?;
        Some(if w < 128 && (b >> (w - 1)) & 1 == 1 {
            (b | (!0u128 << w)) as i128
        } else {
            b as i128
        })
    }

    /// The constant bit pattern and width of `v`, evaluating a bounded
    /// chain of pure ops (`icmp`/`select`/casts/int binops) whose operands
    /// are themselves constant — `7u128.max(1)` arrives as
    /// `select(icmp ugt 7, 1, 7, 1)`, not a literal.
    fn const_bits(&self, v: Value, depth: u32) -> Option<(u128, u32)> {
        let width = |ty: TypeHandle| match classify(self.ctx, ty) {
            TyK::Int(w) => w.min(128),
            _ => 64,
        };
        let int_ty = |v: Value| width(v.get_type(self.ctx));
        if let Some(cv) = self.st.consts.get(v) {
            let w = int_ty(v);
            return match cv {
                ConstVal::Bits(b) => Some((mask(*b, w), w)),
                ConstVal::Zero | ConstVal::Undef => Some((0, w)),
                _ => None,
            };
        }
        if depth >= 8 {
            return None;
        }
        let ctx = self.ctx;
        let Some(op) = v.defining_op() else {
            // `select` on a scalar pair (i128/f128) codegen's branchy —
            // `condbr c, t(ct…), f(cf…)`; the merged argument is still
            // constant when `c` is, e.g. `7u128.max(1)` reaching a `udiv`
            // divisor.
            let blk = v.defining_block()?;
            let ai = v.try_find_index(ctx).ok()?;
            return Some((self.block_arg_bits(blk, ai, depth)?, int_ty(v)));
        };
        let tid = Operation::op_type_id(op, ctx);
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::lower", tracing::Level::DEBUG)
        {
            let id = Operation::get_opid(op, ctx);
            tracing::debug!(target: "pliron::lower", "const_bits {}: {}", depth, id)
        }
        // Indexed `get_operand` instead of a `Vec` snapshot — this runs
        // once per recursion level on every int op's operand chain.
        let og = |i: usize| op.deref(ctx).get_operand(ctx, i);
        let bit = |v| self.const_bits(v, depth + 1);
        let sext = |(b, w): (u128, u32)| -> i128 {
            if w < 128 && (b >> (w - 1)) & 1 == 1 {
                (b | (!0u128 << w)) as i128
            } else {
                b as i128
            }
        };
        let r = if tid == core::any::TypeId::of::<SelectOp>() {
            let (c, _) = bit(og(0))?;
            bit(if c & 1 == 1 { og(1) } else { og(2) })?.0
        } else if tid == core::any::TypeId::of::<ICmpOp>() {
            use ICmpPredicateAttr as P;
            let pred = Operation::get_op::<ICmpOp>(op, ctx).unwrap().predicate(ctx);
            let (a, wa) = bit(og(0))?;
            let (b, _) = bit(og(1))?;
            let (sa, sb) = (sext((a, wa)), sext((b, wa)));
            let r = match pred {
                P::EQ => a == b,
                P::NE => a != b,
                P::SLT => sa < sb,
                P::SLE => sa <= sb,
                P::SGT => sa > sb,
                P::SGE => sa >= sb,
                P::ULT => a < b,
                P::ULE => a <= b,
                P::UGT => a > b,
                P::UGE => a >= b,
            };
            return Some((u128::from(r), 1));
        } else if tid == core::any::TypeId::of::<LoadOp>() && !self.st.volatile.contains(op) {
            // `const 7i128` operands codegen_ssa spills to an alloca come
            // back as loads. Whenever the load executes before any store it
            // reads uninitialized memory (UB), so the value is determined by
            // whichever constant stores can run before it.
            if !self.st.allocas.contains(og(0)) {
                return None;
            }
            let lb = op.deref(ctx).get_parent_block()?;
            let mut stores = Vec::new();
            for u in og(0).uses_iter(ctx) {
                let uop = u.user_op();
                let uid = Operation::op_type_id(uop, ctx);
                // Loads read whatever the matching stores wrote; lifetime
                // markers don't touch memory.
                if uid == core::any::TypeId::of::<LoadOp>()
                    || self
                        .st
                        .intrinsics
                        .get(uop)
                        .is_some_and(|n| n.starts_with("llvm.lifetime"))
                {
                    continue;
                }
                if uid != core::any::TypeId::of::<StoreOp>()
                    || u.find_index(ctx) != 1
                    || self.st.volatile.contains(uop)
                {
                    return None;
                }
                stores.push((uop, bit(uop.deref(ctx).get_operand(ctx, 0))?));
            }
            let (pre, rest): (Vec<_>, Vec<_>) = stores
                .iter()
                .partition(|(uop, _)| uop.deref(ctx).get_parent_block() == Some(lb));
            // A store in the load's own block: the latest one before the load
            // wins outright — nothing can write between them.
            let lops: Vec<Ptr<Operation>> = lb.deref(ctx).collect_vec(ctx);
            let lpos = lops.iter().position(|o| *o == op)?;
            // Unless the block is on a cycle: a store positioned after the
            // load ran on an earlier iteration, so every store is a
            // candidate previous write and no same-block ordering applies.
            let cyclic = self.on_cycle(lb);
            if !cyclic {
                let local = pre
                    .iter()
                    .filter_map(|(uop, s)| {
                        lops.iter()
                            .position(|o| o == uop)
                            .filter(|p| *p < lpos)
                            .map(|p| (p, s))
                    })
                    .max_by_key(|(p, _)| *p);
                if let Some((_, s)) = local {
                    return Some(*s);
                }
            }
            // Stores in other blocks: paths reaching the load either ran one
            // of these or read uninitialized (UB).
            let rest: Vec<_> = if cyclic {
                pre.iter().chain(rest.iter()).copied().collect()
            } else {
                rest
            };
            if rest.is_empty() {
                return None;
            }
            if rest.iter().all(|(_, s)| *s == rest[0].1) {
                rest[0].1.0
            } else if rest.len() == 2 {
                let b1 = rest[0].0.deref(ctx).get_parent_block()?;
                let b2 = rest[1].0.deref(ctx).get_parent_block()?;
                if b1 == b2 {
                    if cyclic {
                        return None;
                    }
                    // Sequential stores in one block: the later wins.
                    let bl: Vec<Ptr<Operation>> = b1.deref(ctx).collect_vec(ctx);
                    let p1 = bl.iter().position(|o| *o == rest[0].0)?;
                    let p2 = bl.iter().position(|o| *o == rest[1].0)?;
                    if p1 > p2 { rest[0].1.0 } else { rest[1].1.0 }
                } else {
                    // `if c { v_t } else { v_f }` arms: each arm must be
                    // single-entry from one shared `condbr`. A constant
                    // condition means the other arm is dead — its store can
                    // never run — so this holds even on a cycle: the last
                    // writer is always the selected arm.
                    let arm = |b: Ptr<BasicBlock>| {
                        let us = b.uses(ctx);
                        (us.len() == 1).then(|| (us[0].user_op(), us[0].find_index(ctx)))
                    };
                    let (t1, i1) = arm(b1)?;
                    let (t2, i2) = arm(b2)?;
                    if t1 != t2
                        || i1 == i2
                        || Operation::op_type_id(t1, ctx) != core::any::TypeId::of::<CondBrOp>()
                    {
                        return None;
                    }
                    let (c, _) = bit(t1.deref(ctx).get_operand(ctx, 0))?;
                    if (i1 == 0) == (c & 1 == 1) {
                        rest[0].1.0
                    } else {
                        rest[1].1.0
                    }
                }
            } else {
                return None;
            }
        } else if tid == core::any::TypeId::of::<ZExtOp>()
            || tid == core::any::TypeId::of::<TruncOp>()
        {
            // The result width masks (`mask` below); a zext's high bits are
            // already zero in the operand's masked pattern.
            bit(og(0))?.0
        } else if tid == core::any::TypeId::of::<SExtOp>() {
            sext(bit(og(0))?) as u128
        } else {
            if op.deref(ctx).get_num_operands() == 0 {
                return None;
            }
            let (a, wa) = bit(og(0))?;
            let (b, _) = if op.deref(ctx).get_num_operands() > 1 {
                bit(og(1))?
            } else {
                (0, wa)
            };
            let (sa, sb) = (sext((a, wa)), sext((b, wa)));
            let v = if tid == core::any::TypeId::of::<AddOp>() {
                a.wrapping_add(b)
            } else if tid == core::any::TypeId::of::<SubOp>() {
                a.wrapping_sub(b)
            } else if tid == core::any::TypeId::of::<MulOp>() {
                a.wrapping_mul(b)
            } else if tid == core::any::TypeId::of::<AndOp>() {
                a & b
            } else if tid == core::any::TypeId::of::<OrOp>() {
                a | b
            } else if tid == core::any::TypeId::of::<XorOp>() {
                a ^ b
            } else if tid == core::any::TypeId::of::<ShlOp>() && b < wa as u128 {
                a.wrapping_shl(b as u32)
            } else if tid == core::any::TypeId::of::<LShrOp>() && b < wa as u128 {
                a.wrapping_shr(b as u32)
            } else if tid == core::any::TypeId::of::<AShrOp>() && b < wa as u128 {
                sa.wrapping_shr(b as u32) as u128
            } else if tid == core::any::TypeId::of::<UDivOp>() && b != 0 {
                a / b
            } else if tid == core::any::TypeId::of::<URemOp>() && b != 0 {
                a % b
            } else if tid == core::any::TypeId::of::<SDivOp>()
                && b != 0
                && !(sa == i128::MIN && sb == -1)
            {
                (sa / sb) as u128
            } else if tid == core::any::TypeId::of::<SRemOp>()
                && b != 0
                && !(sa == i128::MIN && sb == -1)
            {
                (sa % sb) as u128
            } else {
                return None;
            };
            mask(v, wa)
        };
        let w = int_ty(v);
        Some((mask(r, w), w))
    }

    /// The constant bit pattern forwarded to argument `ai` of `blk` —
    /// every predecessor must forward constants. They either all agree, or
    /// the block merges the two arms of one `condbr` whose condition is
    /// itself constant (the `arm` trick from `const_bits`' `LoadOp` case).
    /// `lb` reaches itself over one or more edges (any op's successors).
    /// One SCC pass over the function the first time, then a lookup;
    /// was a reachability search from `lb`'s successors per query.
    fn on_cycle(&self, lb: Ptr<BasicBlock>) -> bool {
        let ctx = self.ctx;
        let walk = || {
            lb.deref(ctx)
                .iter(ctx)
                .flat_map(|o| o.deref(ctx).successors(ctx).collect::<Vec<_>>())
                .any(|s| reaches(ctx, s, lb))
        };
        let Some(r) = lb.deref(ctx).get_parent_region() else {
            return walk();
        };
        let (cr, set) = self.cyc_all.get_or_init(|| (r, all_cycle_blocks(ctx, r)));
        if *cr != r {
            return walk();
        }
        set.contains(&lb)
    }

    fn block_arg_bits(&self, blk: Ptr<BasicBlock>, ai: usize, depth: u32) -> Option<u128> {
        let ctx = self.ctx;
        let bit = |v| self.const_bits(v, depth + 1);
        let mut arms = Vec::new();
        for u in blk.uses_iter(ctx) {
            let uop = u.user_op();
            let si = u.find_index(ctx);
            let o = Operation::get_op_dyn(uop, ctx);
            let &arg = op_cast::<dyn BranchOpInterface>(&*o)?
                .successor_operands(ctx, si)
                .get(ai)?;
            arms.push((uop.deref(ctx).get_parent_block()?, arg));
        }
        if arms.is_empty() {
            return None;
        }
        let mut cs = Vec::with_capacity(arms.len());
        for &(_, a) in &arms {
            cs.push(bit(a)?);
        }
        if cs.iter().all(|c| c == &cs[0]) {
            return Some(cs[0].0);
        }
        if arms.len() != 2 {
            return None;
        }
        let arm = |b: Ptr<BasicBlock>| {
            let us = b.uses(ctx);
            (us.len() == 1).then(|| (us[0].user_op(), us[0].find_index(ctx)))
        };
        let ((b1, _), (b2, _)) = (arms[0], arms[1]);
        let (t1, i1) = arm(b1)?;
        let (t2, i2) = arm(b2)?;
        if t1 != t2
            || i1 == i2
            || Operation::op_type_id(t1, ctx) != core::any::TypeId::of::<CondBrOp>()
        {
            return None;
        }
        let (c, _) = bit(t1.deref(ctx).get_operand(ctx, 0))?;
        Some(if (i1 == 0) == (c & 1 == 1) {
            cs[0].0
        } else {
            cs[1].0
        })
    }

    fn undef_any(&mut self, t: ClType) -> ir::Value {
        if self.st.target.is_x64()
            && crate::env_is("PLIRON_CLIF_UNDEF", "1")
            && matches!(t, clt::I8 | clt::I16 | clt::I32 | clt::I64 | clt::F32 | clt::F64)
        {
            return self.b.ins().undef(t);
        }
        self.iconst_any(t, 0)
    }

    fn iconst_any(&mut self, t: ClType, bits: u128) -> ir::Value {
        if t.is_vector() {
            let mut bytes = bits.to_le_bytes().to_vec();
            debug_assert!(t.bytes() <= 16 || bits == 0, "wide non-zero iconst {t}");
            bytes.resize(t.bytes() as usize, 0);
            let c = self.b.func.dfg.constants.insert(bytes.into());
            return self.b.ins().vconst(t, c);
        }
        if t == clt::I128 {
            let lo = self.b.ins().iconst(clt::I64, bits as u64 as i64);
            let hi = self.b.ins().iconst(clt::I64, (bits >> 64) as u64 as i64);
            self.b.ins().iconcat(lo, hi)
        } else if t.is_int() {
            self.b.ins().iconst(t, mask(bits, t.bits()) as u64 as i64)
        } else if t == clt::F32 {
            self.b.ins().f32const(Ieee32::with_bits(bits as u32))
        } else if t == clt::F64 {
            self.b.ins().f64const(Ieee64::with_bits(bits as u64))
        } else {
            let it = ClType::int(t.bits() as u16).unwrap();
            let i = self.iconst_any(it, bits);
            self.b.ins().bitcast(t, MemFlagsData::new(), i)
        }
    }

    fn bitcast_to(&mut self, t: ClType, x: ir::Value) -> ir::Value {
        let from = self.b.func.dfg.value_type(x);
        let mf = if t.is_vector() || from.is_vector() {
            MemFlagsData::new().with_endianness(ir::Endianness::Little)
        } else {
            MemFlagsData::new()
        };
        self.b.ins().bitcast(t, mf, x)
    }

    /// Reinterpret a leaf list from one type layout as another. Same-width
    /// leaves are a plain bitcast; a wide/narrow split mismatch (one ymm leaf
    /// versus two xmm leaves) cannot be a CLIF bitcast, so round-trip the
    /// leaf bytes through a temporary slot. This is the correctness floor for
    /// type-punned promoted allocas; the AVX2 planner avoids it on hot paths
    /// by choosing one representation for the connected vector types.
    fn convert_leaf_layout(
        &mut self,
        xs: Vals,
        from: &[(u64, ClType)],
        to: &[(u64, ClType)],
    ) -> Vals {
        if xs.len() == to.len()
            && xs
                .iter()
                .zip(to.iter())
                .all(|(x, t)| self.b.func.dfg.value_type(*x).bits() == t.1.bits())
        {
            return xs
                .into_iter()
                .zip(to.iter())
                .map(|(x, t)| {
                    if self.b.func.dfg.value_type(x) == t.1 {
                        x
                    } else {
                        self.bitcast_to(t.1, x)
                    }
                })
                .collect();
        }
        assert_eq!(
            xs.len(),
            from.len(),
            "leaf value count does not match its source layout"
        );
        let end = |ls: &[(u64, ClType)]| {
            ls.iter()
                .map(|&(o, t)| o + t.bytes() as u64)
                .max()
                .unwrap_or(0)
        };
        let sz = end(from).max(end(to));
        let slot = self.slot(sz.max(16), 16);
        for (x, &(o, _)) in xs.iter().zip(from.iter()) {
            self.b
                .ins()
                .store(MemFlagsData::trusted(), *x, slot, o as i32);
        }
        to.iter()
            .map(|&(o, t)| {
                self.b
                    .ins()
                    .load(t, MemFlagsData::trusted(), slot, o as i32)
            })
            .collect()
    }

    /// The native SIMD leaf type of `ty` and how many parts it splits into.
    fn native_leaf(&self, ty: TypeHandle) -> Option<(ClType, usize)> {
        match classify(self.ctx, ty) {
            TyK::Vector(..) => {
                let l = self.ty_leaves(ty);
                let t = l.first()?.1;
                (t.is_vector() && l.iter().all(|x| x.1 == t)).then_some((t, l.len()))
            }
            _ => None,
        }
    }

    /// Build a native vector from per-lane values (a `vconst` when all are constant).
    fn pack_vec(&mut self, t: ClType, elems: &[Value]) -> ir::Value {
        let lb = t.lane_bits() as usize / 8;
        let mut bytes = vec![0u8; t.bytes() as usize];
        let mut all_const = true;
        for (i, e) in elems.iter().enumerate() {
            match self.st.consts.get(*e) {
                Some(ConstVal::Bits(b)) => {
                    bytes[i * lb..(i + 1) * lb].copy_from_slice(&b.to_le_bytes()[..lb])
                }
                Some(ConstVal::Zero | ConstVal::Undef) => {}
                _ => all_const = false,
            }
        }
        let c = self.b.func.dfg.constants.insert(bytes.into());
        let mut v = self.b.ins().vconst(t, c);
        if !all_const {
            for (i, e) in elems.iter().enumerate() {
                let x = self.get1(*e);
                let x = self.as_lane(x, t.lane_type());
                v = self.b.ins().insertlane(v, x, i as u8);
            }
        }
        v
    }

    fn mat(&mut self, ty: TypeHandle, cv: ConstVal) -> Vals {
        if let Some((t, k)) = self.native_leaf(ty) {
            match &cv {
                ConstVal::Agg(elems) => {
                    let per = elems.len() / k;
                    return elems.chunks(per).map(|es| self.pack_vec(t, es)).collect();
                }
                ConstVal::Bytes(bs) => {
                    let mut bytes = bs.clone();
                    bytes.resize(t.bytes() as usize * k, 0);
                    return bytes
                        .chunks(t.bytes() as usize)
                        .map(|c| {
                            let c = self.b.func.dfg.constants.insert(c.to_vec().into());
                            self.b.ins().vconst(t, c)
                        })
                        .collect();
                }
                _ => {}
            }
        }
        match cv {
            ConstVal::Bits(bits) => {
                let lv = self.ty_leaves(ty);
                if lv.len() == 1 {
                    smallvec![self.iconst_any(lv[0].1, bits)]
                } else {
                    // Packed vector constant: `bits` holds the leaves
                    // back-to-back.
                    lv.iter()
                        .map(|&(lo, lt)| {
                            let w = lt.bits() as u64;
                            let m = if w >= 128 {
                                u128::MAX
                            } else {
                                (1u128 << w) - 1
                            };
                            self.iconst_any(lt, bits >> (lo * 8) & m)
                        })
                        .collect()
                }
            }
            ConstVal::Zero => self
                .ty_leaves(ty)
                .iter()
                .map(|&(_, t)| self.iconst_any(t, 0))
                .collect(),
            ConstVal::Undef => {
                let r: Vals = self
                    .ty_leaves(ty)
                    .iter()
                    .map(|&(_, t)| self.undef_any(t))
                    .collect();
                self.undef.extend(r.iter().copied());
                r
            }
            ConstVal::Bytes(bs) => bs
                .iter()
                .map(|b| self.b.ins().iconst(clt::I8, *b as i64))
                .collect(),
            ConstVal::Agg(elems) => elems.iter().flat_map(|e| self.get(*e)).collect(),
            ConstVal::Sym { sym, off } => {
                let base = self.sym_addr(&sym);
                smallvec![if off != 0 {
                    self.b.ins().iadd_imm_s(base, off)
                } else {
                    base
                }]
            }
        }
    }

    fn fref(&mut self, id: FuncId) -> FuncRef {
        if let Some(f) = self.frefs.get(&id) {
            return *f;
        }
        let f = self.m.declare_func_in_func(id, self.b.func);
        self.frefs.insert(id, f);
        f
    }

    fn call_fref(&mut self, id: FuncId) -> FuncRef {
        if !crate::pass_enabled("PLIRON_PLTCALL") {
            return self.fref(id);
        }
        if let Some(f) = self.cfrefs.get(&id) {
            return *f;
        }
        let f = self.m.declare_func_in_func(id, self.b.func);
        self.b.func.dfg.ext_funcs[f].colocated = true;
        self.cfrefs.insert(id, f);
        f
    }

    /// SysV x86-64 host calls — where `%al` carries the xmm vararg count.
    /// Windows x64 has no register count (its varargs duplicate fp args into
    /// GPR slots, which Cranelift signatures can't express, so calls go out
    /// direct and un-duplicated); the wasm-CLIF path uses `pliron.va.buf`,
    /// not a register count.
    fn sysv_x64(&self) -> bool {
        let t = self.m.isa().triple();
        t.architecture == target_lexicon::Architecture::X86_64
            && self.tcfg.pointer_width == target_lexicon::PointerWidth::U64
            && t.operating_system != target_lexicon::OperatingSystem::Windows
    }

    /// Foreign variadic callees can't be given `%al` (the xmm vararg count) by
    /// Cranelift, so calls to them go through a `__pliron_va8.<sym>` stub that
    /// sets it to 8 and tail-jumps (emitted into `st.asm` at emit time).
    /// SysV x86-64 only: on aarch64 there is no register count to fake (Darwin
    /// puts every variadic arg on the stack), so no redirect is needed.
    fn va_sym(&mut self, sym: &str) -> String {
        let foreign_variadic = self.sysv_x64()
            && self.st.funcs.get(sym).is_some_and(|f| {
                !has_body(self.ctx, f.op)
                    && matches!(classify(self.ctx, f.ty), TyK::Func(_, _, true))
            });
        if !foreign_variadic {
            return sym.to_string();
        }
        let t = format!("__pliron_va8.{}", crate::obj_sym(sym));
        if !self.va_fids.contains_key(&t) {
            let sig = Signature::new(self.cc);
            let id = self.m.declare_function(&t, Linkage::Import, &sig).unwrap();
            self.va_fids.insert(t.clone(), id);
        }
        let macho = self.m.isa().triple().binary_format == target_lexicon::BinaryFormat::Macho;
        va_tramps_insert(va_tramp_asm(sym, macho));
        t
    }

    fn sym_addr(&mut self, sym: &str) -> ir::Value {
        let sym = self.va_sym(sym);
        let pt = self.tcfg.pointer_type();
        if let Some(&id) = self.va_fids.get(&sym) {
            let fr = self.fref(id);
            return self.b.ins().func_addr(pt, fr);
        }
        match self
            .ids
            .get(&sym)
            .copied()
            .unwrap_or_else(|| {
                if self.st.dead_fns.contains(&sym) {
                    panic!("reference to dead-stripped local fn {sym}: dead_fns/PLIRON_DEADFREE missed a caller")
                }
                panic!("unknown symbol {sym}")
            })
        {
            Sym::F(id, _) => {
                let fr = self.fref(id);
                self.b.ins().func_addr(pt, fr)
            }
            Sym::D(id, tls) => {
                let gv = *self
                    .gvs
                    .entry(id)
                    .or_insert_with(|| self.m.declare_data_in_func(id, self.b.func));
                if tls && !self.wasm {
                    self.b.ins().tls_value(pt, gv)
                } else {
                    self.b.ins().symbol_value(pt, gv)
                }
            }
        }
    }

    // r[impl clif.lower.libcall]
    fn libcall(
        &mut self,
        name: &str,
        params: &[ClType],
        rets: &[ClType],
        args: &[ir::Value],
    ) -> Vec<ir::Value> {
        // MSVC has no i128/f128 ABI: LLVM passes them byval through pointers
        // and returns them in xmm0. Cranelift's ABI doesn't model that, so
        // spill wide args to stack slots and pass the pointers ourselves, and
        // read the result back as a vector. The wasm path's bookkeeping
        // module carries the host triple — keep 128-bit args direct there
        // (CX splits them to i64 pairs; wsret handles the return side).
        let coff = self.m.isa().triple().binary_format == target_lexicon::BinaryFormat::Coff;
        let wideof = |t: ClType| t == clt::I128 || t == clt::F128;
        let wide = (coff && !self.wasm)
            && (params.iter().any(|t| wideof(*t)) || rets.iter().any(|t| wideof(*t)));
        let mut sig = Signature::new(self.cc);
        let mut call_args: Vec<ir::Value> = Vec::new();
        for (t, a) in params.iter().zip(args.iter()) {
            if wide && wideof(*t) {
                let s = self.slot(16, 16);
                self.b.ins().store(MemFlagsData::trusted(), *a, s, 0);
                sig.params.push(AbiParam::new(self.tcfg.pointer_type()));
                call_args.push(s);
            } else {
                sig.params.push(AbiParam::new(*t));
                call_args.push(*a);
            }
        }
        sig.returns.extend(
            rets.iter()
                .map(|t| AbiParam::new(if wide && wideof(*t) { clt::I8X16 } else { *t })),
        );
        // wasm32's C ABI returns 128-bit scalars through a hidden sret
        // pointer, so a declared `(i128,i128)->i128` sig would clash with the
        // real compiler-rt definition. Pass a slot and load the result back.
        let wsret = self.wasm && rets.iter().any(|t| *t == clt::I128 || *t == clt::F128);
        let sret_slot = wsret.then(|| {
            let s = self.slot(16 * rets.len() as u64, 16);
            sig.params.insert(
                0,
                AbiParam::special(self.tcfg.pointer_type(), ArgumentPurpose::StructReturn),
            );
            call_args.insert(0, s);
            sig.returns.clear();
            s
        });
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::lower", libcall = %name, ?params, ?rets, ?sig);
        }
        let id = self
            .m
            .declare_function(crate::obj_sym(name), Linkage::Import, &sig)
            .unwrap();
        let fr = self.call_fref(id);
        let c = self.b.ins().call(fr, &call_args);
        if let Some(s) = sret_slot {
            return rets
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    self.b
                        .ins()
                        .load(*t, MemFlagsData::trusted(), s, i as i32 * 16)
                })
                .collect();
        }
        let results: Vec<ir::Value> = self.b.inst_results(c).to_vec();
        results
            .iter()
            .zip(rets)
            .map(|(v, t)| {
                if wide && wideof(*t) {
                    // Lane-count-changing bitcasts need a byte order; a
                    // store+load through a slot is simpler.
                    let s = self.slot(16, 16);
                    self.b.ins().store(MemFlagsData::trusted(), *v, s, 0);
                    self.b.ins().load(*t, MemFlagsData::trusted(), s, 0)
                } else {
                    *v
                }
            })
            .collect()
    }

    /// Integer `div`/`rem` elementwise, with an i128 fast path: constant
    /// unsigned divisors become limb magic-multiply sequences instead of
    /// `__udivti3`/`__umodti3` libcalls (~15 insts vs ~100+ cycles).
    /// rustc's `nsw`/`nuw` on a scalar add, sub or mul, as a fact on its
    /// CLIF result (`pliron_clif_opt::vfacts`).
    fn record_nw(&mut self, op: Ptr<Operation>) {
        use pliron_clif_opt::vfacts::{NSW, NUW};
        if !*VFACTS_NW {
            return;
        }
        let ctx = self.ctx;
        let Some(fl) = op.deref(ctx).attr_get::<pliron_llvm::attributes::IntegerOverflowFlagsAttr>(
            ctx,
            &pliron_llvm::op_interfaces::ATTR_KEY_INTEGER_OVERFLOW_FLAGS,
        ) else {
            return;
        };
        let bits = if fl.nsw { NSW } else { 0 } | if fl.nuw { NUW } else { 0 };
        if bits == 0 {
            return;
        }
        let vs = self.get(op.deref(ctx).get_result(ctx, 0));
        // Only a result of the instruction just built: a value reused as
        // the result (a fold) carries its own definition's facts.
        if vs.len() == 1
            && self.b.func.dfg.value_type(vs[0]).is_int()
            && let cranelift_codegen::ir::ValueDef::Result(i, 0) = self.b.func.dfg.value_def(vs[0])
            && matches!(
                self.b.func.dfg.insts[i].opcode(),
                cranelift_codegen::ir::Opcode::Iadd | cranelift_codegen::ir::Opcode::Isub | cranelift_codegen::ir::Opcode::Imul
            )
            && !self.vfacts.nw.contains_key(&vs[0])
            && let cranelift_codegen::ir::InstructionData::Binary { opcode, args } = self.b.func.dfg.insts[i]
        {
            self.vfacts.nw.insert(vs[0], pliron_clif_opt::vfacts::Nw { bits, op: opcode, args });
        }
    }

    /// The `x` of `zext (trunc nuw x)` (`sext (trunc nsw x)` when `signed`)
    /// when the extension goes back to `x`'s own type.
    fn trunc_roundtrip(&self, op: Ptr<Operation>, opnds: &[Value], signed: bool) -> Option<Value> {
        let ctx = self.ctx;
        let t = opnds[0].defining_op()?;
        if !Operation::is_op::<TruncOp>(t, ctx) {
            return None;
        }
        let key = if signed { "pliron_trunc_nsw" } else { "pliron_trunc_nuw" };
        if !pliron_ir_opt::facts::flag(ctx, t, key) {
            return None;
        }
        let x = t.deref(ctx).get_operand(ctx, 0);
        (x.get_type(ctx) == self.res_ty(op)).then_some(x)
    }

    /// `PLIRON_EXACT_DIV=1`: rustc's `exact` division (no remainder:
    /// `ptr.offset_from`, a slice iterator's `len()`) by a constant
    /// `d = 2^k * m`, `m` odd, is a shift by `k` (arithmetic for `sdiv`)
    /// and, for `m > 1`, a multiply by `m`'s inverse mod 2^w: with no
    /// remainder both steps are exact. Scalars up to 64 bits, `d > 0`.
    fn exact_div(&mut self, op: Ptr<Operation>, opnds: &[Value], unsigned: bool) -> bool {
        let ctx = self.ctx;
        if !*EXACT_DIV || !pliron_ir_opt::facts::flag(ctx, op, "pliron_exact") {
            return false;
        }
        let Some(d) = self.const_int(opnds[1]) else { return false };
        let a = self.get(opnds[0]);
        if a.len() != 1 {
            return false;
        }
        let x = a[0];
        let ty = self.b.func.dfg.value_type(x);
        if !ty.is_int() || ty.bits() > 64 {
            return false;
        }
        let w = ty.bits();
        let mask: u64 = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        let d = (d as u64) & mask;
        // signed: a positive divisor only (the sign bit of `d` clear)
        if d == 0 || (!unsigned && d >> (w - 1) & 1 == 1) {
            return false;
        }
        let k = d.trailing_zeros() as i64;
        let m = d >> k;
        let mut v = x;
        if k > 0 {
            v = if unsigned { self.b.ins().ushr_imm(v, k) } else { self.b.ins().sshr_imm(v, k) };
        }
        if m > 1 {
            // Newton's iteration for the inverse of an odd `m` mod 2^64
            let mut inv = m;
            for _ in 0..6 {
                inv = inv.wrapping_mul(2u64.wrapping_sub(m.wrapping_mul(inv)));
            }
            v = self.b.ins().imul_imm(v, (inv & mask) as i64);
        }
        self.set1(op, v);
        true
    }

    fn int_divrem(
        &mut self,
        op: Ptr<Operation>,
        opnds: &[Value],
        lib: &str,
        unsigned: bool,
        rem: bool,
    ) {
        let a = self.get(opnds[0]);
        let b = self.get(opnds[1]);
        let mut r = Vals::new();
        for (x, y) in a.iter().zip(b.iter()) {
            let v = if self.b.func.dfg.value_type(*x) == clt::I128 {
                let d = unsigned
                    .then(|| self.const_int(opnds[1]).map(|d| d as u128))
                    .flatten();
                d.and_then(|d| self.div_u128_const(*x, d, rem))
                    .unwrap_or_else(|| {
                        self.libcall(lib, &[clt::I128, clt::I128], &[clt::I128], &[*x, *y])[0]
                    })
            } else {
                match (unsigned, rem) {
                    (true, false) => self.b.ins().udiv(*x, *y),
                    (true, true) => self.b.ins().urem(*x, *y),
                    (false, false) => self.b.ins().sdiv(*x, *y),
                    (false, true) => self.b.ins().srem(*x, *y),
                }
            };
            r.push(v);
        }
        self.set(op, r);
    }

    /// Unsigned `x / d` or `x % d` for i128 `x` and constant `d`, expanded to
    /// 64-bit limb multiplies (LLVM's `BuildUDIV`): powers of two shift,
    /// otherwise `q = mulhi(x, M) >> s` with the `(x - q)/2 + q` fixup when
    /// the magic needs a 129th bit. `None` asks the caller to libcall.
    ///
    /// Small odd divisors take a cheaper route first (LLVM's own choice on
    /// aarch64): fold `x`'s width-`w` limbs into a u64 congruent mod `d`
    /// (`2^w ≡ 1 (mod d)`), one `urem.i64` finishes the remainder, and the
    /// quotient is `(x - r)·d⁻¹ mod 2^128` — a plain `imul` — instead of the
    /// four-`umulhi` carry chain a full 128×128 magic multiply costs.
    fn div_u128_const(&mut self, x: ir::Value, d: u128, rem: bool) -> Option<ir::Value> {
        if d == 0 {
            return None;
        }
        // Even divisors: pull the shared power of two out of x first.
        let pre = d.trailing_zeros();
        let d_odd = d >> pre;
        let xs = if pre > 0 { self.ushr128_imm(x, pre) } else { x };
        if d_odd > 1 && fold_width(d_odd).is_some() {
            let r = self.rem_u128_fold(xs, d_odd);
            if rem && pre == 0 {
                return Some(self.b.ins().uextend(clt::I128, r));
            }
            // `xs - r` is exactly `q·d`, so one wrap-multiply by the
            // inverse mod 2^128 yields the quotient.
            let r128 = self.b.ins().uextend(clt::I128, r);
            let xr = self.b.ins().isub(xs, r128);
            let inv = self.iconst_any(clt::I128, modinv_u128(d_odd));
            let q = self.b.ins().imul(xr, inv);
            if !rem {
                return Some(q);
            }
            let dc = self.iconst_any(clt::I128, d);
            let qd = self.b.ins().imul(q, dc);
            return Some(self.b.ins().isub(x, qd));
        }
        let mut q = xs;
        if d_odd > 1 {
            let (m, s, add) = magicu128(d_odd);
            let (xl, xh) = self.b.ins().isplit(xs);
            let ml = self.b.ins().iconst(clt::I64, m as u64 as i64);
            let mh = self.b.ins().iconst(clt::I64, (m >> 64) as u64 as i64);
            q = self.mulhi128(xl, xh, ml, mh);
            if add {
                // True magic is 2^128 + M; recover the missing term as
                // q = ((x - mulhi(x, M)) >> 1) + mulhi(x, M).
                let diff = self.b.ins().isub(xs, q);
                let half = self.ushr128_imm(diff, 1);
                q = self.b.ins().iadd(half, q);
            }
            if s > 0 {
                q = self.ushr128_imm(q, s);
            }
        }
        if !rem {
            return Some(q);
        }
        let dc = self.iconst_any(clt::I128, d);
        let qd = self.b.ins().imul(q, dc);
        Some(self.b.ins().isub(x, qd))
    }

    /// `x mod d` as a u64, for odd `d` with `fold_width(d) = Some(w)`:
    /// `x ≡ Σ` limbs of `x` at width `w` `(mod d)` because `2^w ≡ 1`.
    /// The sum is below `2^64` for every legal `w`; `urem.i64` shrinks it
    /// to `[0, d)` unless `d ≥ 2^64` already bounds it.
    fn rem_u128_fold(&mut self, x: ir::Value, d: u128) -> ir::Value {
        let w = fold_width(d).expect("fold_width checked by caller");
        let (lo, hi) = self.b.ins().isplit(x);
        let n = 128usize.div_ceil(w as usize);
        let mut acc = self.limb64(lo, hi, 0, w);
        for i in 1..n as u32 {
            let l = self.limb64(lo, hi, i * w, w);
            acc = self.b.ins().iadd(acc, l);
        }
        if d > u64::MAX as u128 {
            acc
        } else {
            let dc = self.b.ins().iconst(clt::I64, d as u64 as i64);
            self.b.ins().urem(acc, dc)
        }
    }

    /// Bits `[j, j+w)` of the i128 `(lo, hi)` pair as a u64 — an `extr`
    /// pair for limbs straddling the limb boundary, a masked shift for
    /// the rest. `w ≤ 62` keeps the mask and the shifted-out top legal.
    fn limb64(&mut self, lo: ir::Value, hi: ir::Value, j: u32, w: u32) -> ir::Value {
        let mask = (1u64 << w) - 1;
        let v = if j >= 64 {
            self.b.ins().ushr_imm_u(hi, (j - 64) as i64)
        } else if j + w <= 64 {
            let l = self.b.ins().ushr_imm_u(lo, j as i64);
            if j + w == 64 {
                l
            } else {
                let m = self.b.ins().iconst(clt::I64, mask as i64);
                self.b.ins().band(l, m)
            }
        } else {
            let l = self.b.ins().ushr_imm_u(lo, j as i64);
            let h = self.b.ins().ishl_imm_u(hi, (64 - j) as i64);
            let v = self.b.ins().bor(l, h);
            let m = self.b.ins().iconst(clt::I64, mask as i64);
            self.b.ins().band(v, m)
        };
        if j >= 64 && j + w < 128 {
            let m = self.b.ins().iconst(clt::I64, mask as i64);
            self.b.ins().band(v, m)
        } else {
            v
        }
    }

    /// High 128 bits of the 256-bit product of two u128s given as (lo, hi)
    /// u64 limbs: `p3hi : (p1h + p2h + p3l + carries)` where carries bubble
    /// up out of the bits-[127:64] partial sums.
    fn mulhi128(
        &mut self,
        xl: ir::Value,
        xh: ir::Value,
        ml: ir::Value,
        mh: ir::Value,
    ) -> ir::Value {
        let t0 = self.b.ins().umulhi(xl, ml);
        let p1l = self.b.ins().imul(xl, mh);
        let p1h = self.b.ins().umulhi(xl, mh);
        let p2l = self.b.ins().imul(xh, ml);
        let p2h = self.b.ins().umulhi(xh, ml);
        let p3l = self.b.ins().imul(xh, mh);
        let p3h = self.b.ins().umulhi(xh, mh);
        // Bits [191:128] take carry from the [127:64] column.
        let (s1, c1) = self.add_carry64(t0, p1l);
        let (_, c2) = self.add_carry64(s1, p2l);
        let cs = self.b.ins().iadd(c1, c2);
        let (h1, c3) = self.add_carry64(p1h, p2h);
        let (h2, c4) = self.add_carry64(h1, p3l);
        let (h, c5) = self.add_carry64(h2, cs);
        let c45 = self.b.ins().iadd(c4, c5);
        let ch = self.b.ins().iadd(c3, c45);
        let hi = self.b.ins().iadd(p3h, ch);
        self.b.ins().iconcat(h, hi)
    }

    /// `(sum, carry)` for two u64s: `a + b` wraps iff `sum < a`.
    fn add_carry64(&mut self, a: ir::Value, b: ir::Value) -> (ir::Value, ir::Value) {
        let s = self.b.ins().iadd(a, b);
        let c = self.b.ins().icmp(IntCC::UnsignedLessThan, s, a);
        (s, self.b.ins().uextend(clt::I64, c))
    }

    /// `x >> imm` on i128 via its 64-bit limbs: the generic i128 shift
    /// legalization treats constant amounts as variable and emits a
    /// `tst`/`csel` dance, while limb shifts are 2-3 real insts.
    fn ushr128_imm(&mut self, x: ir::Value, imm: u32) -> ir::Value {
        debug_assert!(imm > 0 && imm < 128);
        let (lo, hi) = self.b.ins().isplit(x);
        let (lo, hi) = if imm >= 64 {
            let lo = self.b.ins().ushr_imm_u(hi, (imm - 64) as i64);
            (lo, self.b.ins().iconst(clt::I64, 0))
        } else {
            let l = self.b.ins().ushr_imm_u(lo, imm as i64);
            let c = self.b.ins().ishl_imm_u(hi, (64 - imm) as i64);
            let lo = self.b.ins().bor(l, c);
            (lo, self.b.ins().ushr_imm_u(hi, imm as i64))
        };
        self.b.ins().iconcat(lo, hi)
    }

    /// `llvm.aarch64.neon.{umaxp,uminp,smaxp,sminp,addp}` on 128-bit
    /// integer vectors, inline: the even and the odd lanes of `a ++ b`
    /// (two `shuffle`s, `uzp1`/`uzp2` on aarch64) combined lane by lane.
    /// As a call to its stub the op clobbered every caller-saved
    /// register: memchr's search loop tests four compare results with
    /// `vpmaxq_u8(x, x)`, and lol_html's `TagScanner::data_state` saved
    /// eight registers and spilled four vectors around it on every call
    /// (`tests/parity/umaxp.rs`). `PLIRON_NEON_PAIRWISE=0` keeps the call.
    fn neon_pairwise(&mut self, sym: &str, args: &[ir::Value]) -> Option<ir::Value> {
        let (opn, ty) = sym.strip_prefix("__pliron_llvm_aarch64_neon_")?.split_once('_')?;
        if matches!(opn, "uaddlp" | "saddlp" | "uadalp" | "sadalp") {
            return self.neon_addlp(opn, ty, args);
        }
        let (lane_ty, lb) = match ty {
            "v16i8" => (clt::I8X16, 1usize),
            "v8i16" => (clt::I16X8, 2),
            "v4i32" => (clt::I32X4, 4),
            _ => return None,
        };
        if !matches!(opn, "umaxp" | "uminp" | "smaxp" | "sminp" | "addp")
            || self.wasm
            || pliron_cfg::env_is("PLIRON_NEON_PAIRWISE", "0")
        {
            return None;
        }
        let &[a, b] = args else { return None };
        if self.b.func.dfg.value_type(a) != lane_ty || self.b.func.dfg.value_type(b) != lane_ty {
            return None;
        }
        let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
        let bytes = |b: &mut FunctionBuilder, v: ir::Value| {
            if lane_ty == clt::I8X16 { v } else { b.ins().bitcast(clt::I8X16, mf, v) }
        };
        let (a8, b8) = (bytes(&mut self.b, a), bytes(&mut self.b, b));
        let mut half = |b: &mut FunctionBuilder, odd: usize| {
            let mask: Vec<u8> = (0..16 / lb)
                .flat_map(|j| (0..lb).map(move |k| ((2 * j + odd) * lb + k) as u8))
                .collect();
            let m = b.func.dfg.immediates.push(ir::ConstantData::from(&mask[..]));
            let h = b.ins().shuffle(a8, b8, m);
            if lane_ty == clt::I8X16 { h } else { b.ins().bitcast(lane_ty, mf, h) }
        };
        let (e, o) = (half(&mut self.b, 0), half(&mut self.b, 1));
        Some(match opn {
            "umaxp" => self.b.ins().umax(e, o),
            "uminp" => self.b.ins().umin(e, o),
            "smaxp" => self.b.ins().smax(e, o),
            "sminp" => self.b.ins().smin(e, o),
            _ => self.b.ins().iadd(e, o),
        })
    }

    /// `llvm.aarch64.neon.{u,s}addlp` (pairwise add long: lane `j` of the
    /// result is `x[2j] + x[2j+1]` widened) and `{u,s}adalp` (the same
    /// added to an accumulator), on 128-bit vectors, inline as
    /// `iadd_pairwise(widen_low x, widen_high x)`, which the aarch64 backend
    /// lowers to one `uaddlp`/`saddlp`. simd-adler32's NEON `update` called
    /// the stubs once per 16 bytes (`PLIRON_NEON_ADDLP=0` keeps the call).
    fn neon_addlp(&mut self, opn: &str, ty: &str, args: &[ir::Value]) -> Option<ir::Value> {
        static ON: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_NEON_ADDLP", "1"));
        if self.wasm || !*ON {
            return None;
        }
        let (wide, narrow) = match ty {
            "v8i16_v16i8" => (clt::I16X8, clt::I8X16),
            "v4i32_v8i16" => (clt::I32X4, clt::I16X8),
            _ => return None,
        };
        let acc = opn.ends_with("alp");
        let x = match (acc, args) {
            (false, &[x]) => x,
            (true, &[_, x]) => x,
            _ => return None,
        };
        if self.b.func.dfg.value_type(x) != narrow
            || (acc && self.b.func.dfg.value_type(args[0]) != wide)
        {
            return None;
        }
        let (lo, hi) = if opn.starts_with('u') {
            (self.b.ins().uwiden_low(x), self.b.ins().uwiden_high(x))
        } else {
            (self.b.ins().swiden_low(x), self.b.ins().swiden_high(x))
        };
        let p = self.b.ins().iadd_pairwise(lo, hi);
        if !acc {
            return Some(p);
        }
        Some(self.b.ins().iadd(args[0], p))
    }

    fn set(&mut self, op: Ptr<Operation>, vals: Vals) {
        let r = op.deref(self.ctx).get_result(self.ctx, 0);
        self.vals.insert(r, vals);
    }

    fn set1(&mut self, op: Ptr<Operation>, v: ir::Value) {
        // Non-null facts on any single-result op (loads mark their own;
        // `assume(x != null)` marks `x`'s op, see `State::ne_null`).
        if self.st.nonnull.contains(op) {
            self.nonnull.insert(v);
        }
        self.set(op, smallvec![v]);
    }

    /// `op` is a pure int-producing op in `const_bits`' evaluable set (the
    /// loads const_bits resolves are operands, not top-level results).
    fn op_int_constable(&self, op: Ptr<Operation>, tid: core::any::TypeId) -> bool {
        use core::any::TypeId as T;
        const EVAL: &[T] = &[
            T::of::<ICmpOp>(),
            T::of::<SelectOp>(),
            T::of::<AddOp>(),
            T::of::<SubOp>(),
            T::of::<MulOp>(),
            T::of::<AndOp>(),
            T::of::<OrOp>(),
            T::of::<XorOp>(),
            T::of::<ShlOp>(),
            T::of::<LShrOp>(),
            T::of::<AShrOp>(),
            T::of::<UDivOp>(),
            T::of::<URemOp>(),
            T::of::<SDivOp>(),
            T::of::<SRemOp>(),
        ];
        if !EVAL.contains(&tid) {
            return false;
        }
        matches!(classify(self.ctx, self.res_ty(op)), TyK::Int(_))
    }

    fn res_ty(&self, op: Ptr<Operation>) -> TypeHandle {
        op.deref(self.ctx)
            .get_result(self.ctx, 0)
            .get_type(self.ctx)
    }

    fn int_width(&self, t: TypeHandle) -> u32 {
        match classify(self.ctx, t) {
            TyK::Int(w) => w,
            TyK::Ptr => 64,
            k => panic!("int width of {k:?}"),
        }
    }

    /// Resize an integer to `t` (zero-extending).
    fn resize(&mut self, x: ir::Value, t: ClType, signed: bool) -> ir::Value {
        let ft = self.b.func.dfg.value_type(x);
        if ft == t {
            x
        } else if ft.bits() > t.bits() {
            self.b.ins().ireduce(t, x)
        } else if signed {
            self.b.ins().sextend(t, x)
        } else {
            self.b.ins().uextend(t, x)
        }
    }

    /// Operand/successor snapshots go through `self`'s scratch buffers
    /// (take/putback) so the per-op loop doesn't allocate two `Vec`s —
    /// plus the two `operand_defs`/`successor_defs` allocs underneath
    /// `operands()`/`successors()` — per op.
    fn lower_op(&mut self, op: Ptr<Operation>) {
        let mut opnds = std::mem::take(&mut self.opnds);
        let mut succs = std::mem::take(&mut self.succs);
        opnds.clear();
        succs.clear();
        {
            let o = op.deref(self.ctx);
            // `-g`: an op with no location (pass-made) keeps the previous
            // op's, as its code usually belongs to the same statement.
            let l = o.dbg_loc();
            if l != 0 {
                set_dbg_srcloc(&mut self.b, l);
            }
            o.operand_defs_into(self.ctx, &mut opnds);
            o.successor_defs_into(self.ctx, &mut succs);
        }
        self.noret_last = std::mem::take(&mut self.noret_next);
        self.lower_op_inner(op, &opnds, &succs);
        self.opnds = opnds;
        self.succs = succs;
    }

    fn lower_op_inner(&mut self, op: Ptr<Operation>, opnds: &[Value], succs: &[Ptr<BasicBlock>]) {
        let ctx = self.ctx;
        // One dense-table lookup for the whole dispatch chain: every
        // `is!` arm is then a `TypeId` compare instead of an `OpId`
        // string compare.
        let tid = Operation::op_type_id(op, ctx);
        macro_rules! is {
            ($t:ty) => {
                tid == ::core::any::TypeId::of::<$t>()
            };
        }
        macro_rules! binop {
            ($m:ident) => {{
                let a = self.get(opnds[0]);
                let b = self.get(opnds[1]);
                let r: Vals = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| self.b.ins().$m(*x, *y))
                    .collect();
                self.set(op, r);
            }};
        }
        macro_rules! float_binop {
            ($m:ident, $tf:expr) => {{
                let a = self.get(opnds[0]);
                let b = self.get(opnds[1]);
                let mut r = Vals::new();
                for (x, y) in a.iter().zip(b.iter()) {
                    let t = self.b.func.dfg.value_type(*x);
                    // Cranelift can't do f16/f128 arithmetic, and the
                    // compiler-builtins f16 set is incomplete (`__divhf3` is
                    // missing), so f16 promotes to f32 — exact in, single
                    // rounding out — while f128 uses the quad helpers.
                    let v = if t == clt::F16 && !self.fn_has_fp16 {
                        let x = self.h2f(*x);
                        let y = self.h2f(*y);
                        let v = self.b.ins().$m(x, y);
                        self.f2h(v)
                    } else if t == clt::F128 {
                        self.libcall($tf, &[t, t], &[t], &[*x, *y])[0]
                    } else {
                        self.b.ins().$m(*x, *y)
                    };
                    r.push(v);
                }
                self.set(op, r);
            }};
        }

        // Lower-time constant fold: evaluable pure ops (select/icmp/int
        // binops over constants, including alloca-loaded i128 consts) emit
        // iconst directly. rustc's mir-opts leave some constant expressions
        // unfolded (`7u128.max(1)` lowers to `select(icmp ..)`); folding
        // here also collapses their dependent Assert(cond) checks.
        if self.lowerfold && self.op_int_constable(op, tid) {
            let r = op.deref(ctx).get_result(ctx, 0);
            let t = self.ty_leaves(r.get_type(ctx));
            if t.len() == 1 {
                if let Some((b, _)) = self.const_bits(r, 0) {
                    let v = self.iconst_any(t[0].1, b);
                    return self.set1(op, v);
                }
            }
        }

        if is!(ReturnOp) {
            let vs = match opnds.first() {
                Some(v) => self.get(*v),
                None => Vals::new(),
            };
            self.b.ins().return_(&vs);
            self.terminated = true;
        } else if is!(UnreachableOp) {
            // Right after a noreturn call (in the same block, or as an
            // invoke's normal-return block): a trap emission may drop.
            let code = if self.noret_last != 0 {
                TrapCode::NORETURN_CALL
            } else {
                TrapCode::unwrap_user(2)
            };
            self.b.ins().trap(code);
            self.terminated = true;
        } else if is!(BrOp) {
            // An invoke of a noreturn callee: its normal-return edge goes to
            // `unreachable`, so the continuation is a droppable trap.
            if self.noret_last == 2
                && opnds.is_empty()
                && succs[0]
                    .deref(ctx)
                    .iter(ctx)
                    .next()
                    .is_some_and(|o| Operation::is_op::<UnreachableOp>(o, ctx))
            {
                self.b.ins().trap(TrapCode::NORETURN_CALL);
            } else {
                let d = self.blocks[&succs[0]];
                let a = self.block_args(opnds);
                self.b.ins().jump(d, &a);
            }
            self.terminated = true;
        } else if is!(SwitchOp) {
            let sw = Operation::get_op::<SwitchOp>(op, ctx).unwrap();
            let x = self.get1(opnds[0]);
            let cases = sw.cases(ctx);
            assert!(
                sw.default_dest_operands(ctx).is_empty()
                    && cases.iter().all(|c| c.dest_opds.is_empty()),
                "switch with block arguments"
            );
            let d = self.blocks[&sw.default_dest(ctx)];
            let vals: Vec<(u128, Block)> = cases
                .iter()
                .map(|c| (c.value.value().to_u128(), self.blocks[&c.dest]))
                .collect();
            // `PLIRON_COLD_SWITCH=1`: rustc's cold arms (`switch_with_weights`)
            // as cold blocks, when the switch is their only way in.
            if *COLD_SWITCH && let Some((idx, cold_default)) = pliron_ir_opt::facts::cold_cases(ctx, op) {
                let mut cold: Vec<Ptr<pliron::basic_block::BasicBlock>> = idx.iter().filter_map(|&i| cases.get(i).map(|c| c.dest)).collect();
                if cold_default {
                    cold.push(sw.default_dest(ctx));
                }
                for pb in cold {
                    if pb.preds(ctx).len() == 1 {
                        self.b.set_cold_block(self.blocks[&pb]);
                    }
                }
            }
            let dead_default = sw
                .default_dest(ctx)
                .deref(ctx)
                .iter(ctx)
                .next()
                .is_some_and(|o| Operation::is_op::<UnreachableOp>(o, ctx));
            if !self.gcc_switch(x, &vals, d, dead_default)
                && !self.small_switch(x, &vals, d, dead_default)
                && !self.bittest_switch(x, &vals, d, dead_default)
                && !self.dense_switch(x, &vals, d, dead_default)
            {
                if self.b.func.dfg.value_type(x) == clt::I128 {
                    // `Switch::emit` subtracts a case cluster's minimum via
                    // `iadd_imm_s(val, (min as i64).wrapping_neg())`, which is
                    // only valid mod 2^64 — wrong for i128 indices. Split into
                    // a switch on the high half whose cases each switch on the
                    // low half.
                    let (lo, hi) = self.b.ins().isplit(x);
                    let mut by_hi: std::collections::BTreeMap<u64, Vec<(u64, ir::Block)>> =
                        Default::default();
                    for &(v, b) in &vals {
                        by_hi
                            .entry((v >> 64) as u64)
                            .or_default()
                            .push((v as u64, b));
                    }
                    let mut hi_switch = cranelift_frontend::Switch::new();
                    let groups: Vec<(ir::Block, Vec<(u64, ir::Block)>)> = by_hi
                        .values()
                        .map(|g| {
                            let blk = self.b.create_block();
                            (blk, g.clone())
                        })
                        .collect();
                    for (&h, &(blk, _)) in by_hi.keys().zip(groups.iter()) {
                        hi_switch.set_entry(h as u128, blk);
                    }
                    hi_switch.emit(&mut self.b, hi, d);
                    for (blk, group) in groups {
                        self.b.switch_to_block(blk);
                        let mut lo_switch = cranelift_frontend::Switch::new();
                        for (v, b) in group {
                            lo_switch.set_entry(v as u128, b);
                        }
                        lo_switch.emit(&mut self.b, lo, d);
                        self.b.seal_block(blk);
                    }
                } else {
                    let mut s = cranelift_frontend::Switch::new();
                    for &(v, b) in &vals {
                        s.set_entry(v, b);
                    }
                    s.emit(&mut self.b, x, d);
                }
            }
            self.terminated = true;
        } else if is!(CondBrOp) {
            let c = self.get1(opnds[0]);
            let (t, e) = (self.blocks[&succs[0]], self.blocks[&succs[1]]);
            let cb = Operation::get_op::<CondBrOp>(op, ctx).unwrap();
            let ta = self.block_args(&cb.get_true_dest_operands(ctx));
            let ea = self.block_args(&cb.get_false_dest_operands(ctx));
            self.b.ins().brif(c, t, &ta, e, &ea);
            self.terminated = true;
        } else if is!(ICmpOp) {
            use ICmpPredicateAttr as P;
            let pred = Operation::get_op::<ICmpOp>(op, ctx).unwrap().predicate(ctx);
            let cc = match pred {
                P::EQ => IntCC::Equal,
                P::NE => IntCC::NotEqual,
                P::SLT => IntCC::SignedLessThan,
                P::SLE => IntCC::SignedLessThanOrEqual,
                P::SGT => IntCC::SignedGreaterThan,
                P::SGE => IntCC::SignedGreaterThanOrEqual,
                P::ULT => IntCC::UnsignedLessThan,
                P::ULE => IntCC::UnsignedLessThanOrEqual,
                P::UGT => IntCC::UnsignedGreaterThan,
                P::UGE => IntCC::UnsignedGreaterThanOrEqual,
            };
            let a = self.get(opnds[0]);
            let b = self.get(opnds[1]);
            let r: Vals = a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| self.b.ins().icmp(cc, *x, *y))
                .collect();
            self.set(op, r);
        } else if is!(FCmpOp) {
            use FCmpPredicateAttr as P;
            let pred = Operation::get_op::<FCmpOp>(op, ctx).unwrap().predicate(ctx);
            let a = self.get1(opnds[0]);
            let b = self.get1(opnds[1]);
            let cc = match pred {
                P::False | P::True => {
                    let v = self.b.ins().iconst(clt::I8, matches!(pred, P::True) as i64);
                    return self.set1(op, v);
                }
                P::OEQ => FloatCC::Equal,
                P::OGT => FloatCC::GreaterThan,
                P::OGE => FloatCC::GreaterThanOrEqual,
                P::OLT => FloatCC::LessThan,
                P::OLE => FloatCC::LessThanOrEqual,
                P::ONE => FloatCC::OrderedNotEqual,
                P::ORD => FloatCC::Ordered,
                P::UNO => FloatCC::Unordered,
                P::UEQ => FloatCC::UnorderedOrEqual,
                P::UGT => FloatCC::UnorderedOrGreaterThan,
                P::UGE => FloatCC::UnorderedOrGreaterThanOrEqual,
                P::ULT => FloatCC::UnorderedOrLessThan,
                P::ULE => FloatCC::UnorderedOrLessThanOrEqual,
                P::UNE => FloatCC::NotEqual,
            };
            if self.b.func.dfg.value_type(a) == clt::F128 {
                // x64 Cranelift cannot compare f128: lower via compiler-rt
                // `__*tf2` comparison helpers, as LLVM does.
                let lc = |this: &mut Self, s: &str| {
                    this.libcall(s, &[clt::F128, clt::F128], &[clt::I32], &[a, b])[0]
                };
                let z = |this: &mut Self| this.b.ins().iconst(clt::I32, 0);
                let eq = |this: &mut Self, r: ir::Value| {
                    let z = this.b.ins().iconst(clt::I32, 0);
                    this.b.ins().icmp(IntCC::Equal, r, z)
                };
                let cmp = match pred {
                    P::False | P::True => {
                        let v = self.b.ins().iconst(clt::I8, matches!(pred, P::True) as i64);
                        return self.set1(op, v);
                    }
                    P::OEQ => {
                        let r = lc(self, "__eqtf2");
                        eq(self, r)
                    }
                    P::OGT => {
                        let r = lc(self, "__gttf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::SignedGreaterThan, r, z)
                    }
                    P::OGE => {
                        let r = lc(self, "__getf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, r, z)
                    }
                    P::OLT => {
                        let r = lc(self, "__lttf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::SignedLessThan, r, z)
                    }
                    P::OLE => {
                        let r = lc(self, "__letf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::SignedLessThanOrEqual, r, z)
                    }
                    P::UNE => {
                        let r = lc(self, "__netf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::NotEqual, r, z)
                    }
                    P::ORD => {
                        let r = lc(self, "__unordtf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::Equal, r, z)
                    }
                    P::UNO => {
                        let r = lc(self, "__unordtf2");
                        let z = z(self);
                        self.b.ins().icmp(IntCC::NotEqual, r, z)
                    }
                    P::ONE => {
                        let u = {
                            let r = lc(self, "__unordtf2");
                            let z = z(self);
                            self.b.ins().icmp(IntCC::Equal, r, z)
                        };
                        let n = {
                            let r = lc(self, "__netf2");
                            let z = z(self);
                            self.b.ins().icmp(IntCC::NotEqual, r, z)
                        };
                        self.b.ins().band(u, n)
                    }
                    P::UEQ | P::UGT | P::UGE | P::ULT | P::ULE => {
                        let u = {
                            let r = lc(self, "__unordtf2");
                            let z = z(self);
                            self.b.ins().icmp(IntCC::NotEqual, r, z)
                        };
                        let o = match pred {
                            P::UEQ => {
                                let r = lc(self, "__eqtf2");
                                eq(self, r)
                            }
                            P::UGT => {
                                let r = lc(self, "__gttf2");
                                let z = z(self);
                                self.b.ins().icmp(IntCC::SignedGreaterThan, r, z)
                            }
                            P::UGE => {
                                let r = lc(self, "__getf2");
                                let z = z(self);
                                self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, r, z)
                            }
                            P::ULT => {
                                let r = lc(self, "__lttf2");
                                let z = z(self);
                                self.b.ins().icmp(IntCC::SignedLessThan, r, z)
                            }
                            _ => {
                                let r = lc(self, "__letf2");
                                let z = z(self);
                                self.b.ins().icmp(IntCC::SignedLessThanOrEqual, r, z)
                            }
                        };
                        self.b.ins().bor(u, o)
                    }
                };
                return self.set1(op, cmp);
            }
            if self.b.func.dfg.value_type(a) == clt::F16 && !self.fn_has_fp16 {
                // Cranelift has no f16 compare either; promote both sides to
                // f32 (lossless, preserves every predicate incl. NaN cases)
                // via compiler-builtins and compare there.
                let a = self.h2f(a);
                let b = self.h2f(b);
                let r = self.b.ins().fcmp(cc, a, b);
                return self.set1(op, r);
            }
            let r = self.b.ins().fcmp(cc, a, b);
            self.set1(op, r);
        } else if is!(AddOp) {
            binop!(iadd);
            self.record_nw(op);
        } else if is!(SubOp) {
            binop!(isub);
            self.record_nw(op);
        } else if is!(MulOp) {
            binop!(imul);
            self.record_nw(op);
        } else if is!(AndOp) {
            binop!(band)
        } else if is!(OrOp) {
            // `PLIRON_DISJOINT_ADD=1`: rustc's `or disjoint` (no bit set in
            // both) is an add, which Cranelift folds into address modes.
            if *DISJOINT_ADD && pliron_ir_opt::facts::flag(ctx, op, "pliron_disjoint") {
                binop!(iadd)
            } else {
                binop!(bor)
            }
        } else if is!(XorOp) {
            binop!(bxor)
        } else if is!(ShlOp) {
            if !self.shift_i128_const(op, opnds, 0) && !self.shift_vec(op, opnds, 0) {
                binop!(ishl)
            }
        } else if is!(LShrOp) {
            if !self.shift_i128_const(op, opnds, 1) && !self.shift_vec(op, opnds, 1) {
                binop!(ushr)
            }
        } else if is!(AShrOp) {
            if !self.shift_i128_const(op, opnds, 2) && !self.shift_vec(op, opnds, 2) {
                binop!(sshr)
            }
        } else if is!(UDivOp) {
            if !self.exact_div(op, opnds, true) {
                self.int_divrem(op, opnds, "__udivti3", true, false)
            }
        } else if is!(SDivOp) {
            if !self.exact_div(op, opnds, false) {
                self.int_divrem(op, opnds, "__divti3", false, false)
            }
        } else if is!(URemOp) {
            self.int_divrem(op, opnds, "__umodti3", true, true)
        } else if is!(SRemOp) {
            self.int_divrem(op, opnds, "__modti3", false, true)
        } else if is!(FAddOp) {
            float_binop!(fadd, "__addtf3")
        } else if is!(FSubOp) {
            float_binop!(fsub, "__subtf3")
        } else if is!(FMulOp) {
            float_binop!(fmul, "__multf3")
        } else if is!(FDivOp) {
            float_binop!(fdiv, "__divtf3")
        } else if is!(FRemOp) {
            let a = self.get1(opnds[0]);
            let b = self.get1(opnds[1]);
            let t = self.b.func.dfg.value_type(a);
            let r = if t == clt::F16 {
                let a = self.h2f(a);
                let b = self.h2f(b);
                let m = self.libcall("fmodf", &[clt::F32, clt::F32], &[clt::F32], &[a, b])[0];
                self.f2h(m)
            } else if t == clt::F128 {
                // compiler-builtins' libm port exports `fmodf128`.
                self.libcall("fmodf128", &[t, t], &[t], &[a, b])[0]
            } else {
                let name = if t == clt::F32 { "fmodf" } else { "fmod" };
                self.libcall(name, &[t, t], &[t], &[a, b])[0]
            };
            self.set1(op, r);
        } else if is!(FNegOp) {
            let a = self.get(opnds[0]);
            let r = a.iter().map(|x| self.fneg(*x)).collect();
            self.set(op, r);
        } else if (is!(ZExtOp) || is!(SExtOp)) && *TRUNC_FLAGS && let Some(x) = self.trunc_roundtrip(op, opnds, is!(SExtOp)) {
            // `PLIRON_TRUNC_FLAGS=1`: `zext (trunc nuw x)` / `sext (trunc nsw
            // x)` back to `x`'s type is `x` (rustc's `unchecked_{u,s}trunc`).
            let v = self.get(x);
            self.set(op, v);
        } else if is!(TruncOp) || is!(ZExtOp) || is!(SExtOp) || is!(PtrToIntOp) || is!(IntToPtrOp) {
            let src_w = self.int_width(opnds[0].get_type(ctx));
            let dst_w = self.int_width(self.res_ty(op));
            let xs = self.get(opnds[0]);
            let dts = self.ty_leaves(self.res_ty(op));
            let mut r = Vals::new();
            for (x, &(_, t)) in xs.into_iter().zip(dts.iter()) {
                // trunc-to-i1 always materializes bit 0. rustc's `!range
                // [0,2)` on a bool byte load is a logical fact about memory
                // contents, not a physical-bits guarantee: a later CLIF pass
                // can rewrite the byte load's producer into shift/trunc
                // extraction of a wider word (loadfwd forwarding into a
                // wide-store memcpy source, then slotprom promoting it) —
                // the same logical i8 value with garbage in the upper bits.
                // The mask skipped on that premise reached bool return
                // registers dirty and broke callers branching on the full
                // word (the stage2 `impl_is_of_trait` miscompile).
                let v = if is!(TruncOp) && dst_w == 1 {
                    let x = self.resize(x, clt::I8, false);
                    self.b.ins().band_imm_u(x, 1)
                } else if is!(SExtOp) && src_w == 1 {
                    let x = self.b.ins().ineg(x);
                    self.resize(x, t, true)
                } else {
                    self.resize(x, t, is!(SExtOp))
                };
                r.push(v);
            }
            self.set(op, r);
        } else if (is!(FPTruncOp) || is!(FPExtOp))
            && self.ty_leaves(opnds[0].get_type(self.ctx))[0].1.is_vector()
            && self.ty_leaves(self.res_ty(op))[0].1.is_vector()
        {
            // Only bf16/packed-f16 <-> f32 vectors reach here unsplit (scalarize).
            let xs = self.get(opnds[0]);
            let rts: Vec<ClType> = self
                .ty_leaves(self.res_ty(op))
                .iter()
                .map(|l| l.1)
                .collect();
            let half = |t: ClType| t.lane_type() == clt::F16;
            // Wide bf16 leaves (NATIVE_BF16) are f16-bit containers too.
            let bfv = |ty: TypeHandle| {
                ty.deref(self.ctx)
                    .downcast_ref::<pliron_llvm::types::VectorType>()
                    .is_some_and(|v| {
                        v.elem_type()
                            .deref(self.ctx)
                            .is::<pliron::builtin::types::BF16Type>()
                    })
            };
            let bf = bfv(if is!(FPExtOp) {
                opnds[0].get_type(self.ctx)
            } else {
                self.res_ty(op)
            });
            let r = if half(rts[0]) || half(self.b.func.dfg.value_type(xs[0])) {
                let mut r = Vals::new();
                if xs.len() == rts.len() {
                    for (&x, &t) in xs.iter().zip(&rts) {
                        r.push(match (is!(FPExtOp), bf) {
                            (true, false) => self.b.ins().fvpromote_f16(t, x),
                            (false, false) => self.b.ins().fvdemote_f16(t, x),
                            (true, true) => self.b.ins().fvpromote_bf16(t, x),
                            (false, true) if self.fn_has_bf16 => {
                                self.b.ins().fvdemote_bf16(t, x)
                            }
                            (false, true) => {
                                // Software fallback when `has_bf16` is false:
                                // narrow via `f32x4_to_bf16_bits` + `unarrow`
                                // and take the low 64 bits as `t` (`f16x4`).
                                let mf = MemFlagsData::new()
                                    .with_endianness(ir::Endianness::Little);
                                let lo = self.f32x4_to_bf16_bits(x);
                                let narrow = self.b.ins().unarrow(lo, lo);
                                let q = self.b.ins().bitcast(clt::I64X2, mf, narrow);
                                let h = self.b.ins().extractlane(q, 0);
                                self.b.ins().bitcast(t, mf, h)
                            }
                        });
                    }
                } else if is!(FPExtOp) {
                    // f16x8 (aarch64) / f16x32 (AVX512-FP16) <-> pairs of f32x4 / f32x16.
                    debug_assert_eq!(xs.len() * 2, rts.len());
                    for &x in xs.iter() {
                        r.push(self.b.ins().fvpromote_f16_lo(rts[0], x));
                        r.push(self.b.ins().fvpromote_f16_hi(rts[0], x));
                    }
                } else {
                    debug_assert_eq!(xs.len(), rts.len() * 2);
                    for p in xs.chunks(2) {
                        r.push(self.b.ins().fvdemote_f16_pair(p[0], p[1]));
                    }
                }
                r
            } else {
                let r = self.vcast_bf16(is!(FPExtOp), &xs);
                assert_eq!(
                    r.len(),
                    rts.len(),
                    "vcast_bf16 leaf count mismatch: got {} leaves, expected {}",
                    r.len(),
                    rts.len()
                );
                assert!(
                    r.iter()
                        .zip(&rts)
                        .all(|(&v, &t)| self.b.func.dfg.value_type(v) == t),
                    "vcast_bf16 leaf type mismatch"
                );
                r
            };
            self.set(op, r);
        } else if is!(FPTruncOp) || is!(FPExtOp) {
            let x = self.get1(opnds[0]);
            let t = self.ty_leaves(self.res_ty(op))[0].1;
            // `PLIRON_VSPLAT=1`: `fdemote(fpromote(h))` back to `h`'s exact type
            // is an identity (catches post-SROA f16 -> f32 -> f16 lane round trips).
            // Guard on pliron's result type not being `bf16`: both `f16` and
            // `bf16` lower to `clt::F16`, so `f16 -> f32 -> bf16` must not fold.
            if is!(FPTruncOp)
                && crate::env_is("PLIRON_VSPLAT", "1")
                && !self.res_ty(op).deref(ctx).is::<pliron::builtin::types::BF16Type>()
            {
                let xr = self.b.func.dfg.resolve_aliases(x);
                if let Some(inst) = self.b.func.dfg.value_def(xr).inst()
                    && let ir::InstructionData::Unary {
                        opcode: ir::Opcode::Fpromote,
                        arg,
                    } = self.b.func.dfg.insts[inst]
                    && self.b.func.dfg.value_type(arg) == t
                {
                    self.set1(op, arg);
                    return;
                }
            }
            let from = self.b.func.dfg.value_type(x);
            let bf = |ty: TypeHandle| ty.deref(self.ctx).is::<pliron::builtin::types::BF16Type>();
            let r = if is!(FPExtOp) && bf(opnds[0].get_type(self.ctx)) {
                let f = self.bf16_to_f32(x);
                if t == clt::F32 {
                    f
                } else {
                    self.b.ins().fpromote(t, f)
                }
            } else if is!(FPTruncOp) && bf(self.res_ty(op)) {
                let f = if from == clt::F32 {
                    x
                } else {
                    self.b.ins().fdemote(clt::F32, x)
                };
                self.f32_to_bf16(f)
            } else if from == clt::F16 && t == clt::F32 {
                self.h2f(x)
            } else if from == clt::F32 && t == clt::F16 {
                self.f2h(x)
            } else if [from, t].iter().any(|t| *t == clt::F16 || *t == clt::F128) {
                // Cranelift x64 can't convert f16/f128; use compiler-builtins.
                let l = |t: ClType| match t {
                    clt::F16 => "hf",
                    clt::F32 => "sf",
                    clt::F64 => "df",
                    _ => "tf",
                };
                let f = format!(
                    "__{}{}{}2",
                    if is!(FPTruncOp) { "trunc" } else { "extend" },
                    l(from),
                    l(t)
                );
                self.libcall(&f, &[from], &[t], &[x])[0]
            } else if is!(FPTruncOp) {
                self.b.ins().fdemote(t, x)
            } else {
                self.b.ins().fpromote(t, x)
            };
            self.set1(op, r);
        } else if is!(FPToUIOp) || is!(FPToSIOp) {
            let x = self.get1(opnds[0]);
            let t = self.ty_leaves(self.res_ty(op))[0].1;
            let r = self.fcvt_sat(is!(FPToSIOp), t, x);
            self.set1(op, r);
        } else if is!(UIToFPOp) || is!(SIToFPOp) {
            let x = self.get1(opnds[0]);
            let t = self.ty_leaves(self.res_ty(op))[0].1;
            let signed = is!(SIToFPOp);
            let ft = self.b.func.dfg.value_type(x);
            let x = if ft.bits() < 32 {
                self.resize(x, clt::I32, signed)
            } else {
                x
            };
            let it = self.b.func.dfg.value_type(x);
            let r = if t == clt::F16 {
                // compiler-builtins doesn't ship `__float*hf`; go via f32.
                let f32v = if it == clt::I128 {
                    let name = if signed {
                        "__floattisf"
                    } else {
                        "__floatuntisf"
                    };
                    self.libcall(name, &[clt::I128], &[clt::F32], &[x])[0]
                } else if signed {
                    self.b.ins().fcvt_from_sint(clt::F32, x)
                } else {
                    self.b.ins().fcvt_from_uint(clt::F32, x)
                };
                self.f2h(f32v)
            } else if t == clt::F128 {
                // No cranelift int->f128 conversion either; compiler-builtins.
                let isx = match it.bits() {
                    128 => "t",
                    64 => "d",
                    _ => "s",
                };
                let name = format!("__float{}{}itf", if signed { "" } else { "un" }, isx);
                self.libcall(&name, &[it], &[t], &[x])[0]
            } else if ft == clt::I128 {
                let name = match (signed, t == clt::F32) {
                    (true, true) => "__floattisf",
                    (true, false) => "__floattidf",
                    (false, true) => "__floatuntisf",
                    (false, false) => "__floatuntidf",
                };
                self.libcall(name, &[clt::I128], &[t], &[x])[0]
            } else {
                let x = if ft.bits() < 32 {
                    self.resize(x, clt::I32, signed)
                } else {
                    x
                };
                if signed {
                    self.b.ins().fcvt_from_sint(t, x)
                } else {
                    self.b.ins().fcvt_from_uint(t, x)
                }
            };
            self.set1(op, r);
        } else if is!(BitcastOp) || is!(AddrSpaceCastOp) || is!(FreezeOp) {
            let xs = self.get(opnds[0]);
            let dts = self.ty_leaves(self.res_ty(op));
            let sts: Vec<ClType> = xs.iter().map(|x| self.b.func.dfg.value_type(*x)).collect();
            let r: Vals = if dts.iter().map(|d| d.1).eq(sts.iter().copied()) {
                xs
            } else if xs.len() == dts.len()
                && sts
                    .iter()
                    .zip(dts.iter())
                    .all(|(s, d)| s.bits() == d.1.bits())
            {
                xs.iter()
                    .zip(dts.iter())
                    .map(|(x, d)| self.bitcast_to(d.1, *x))
                    .collect()
            } else {
                let (sz, _) = size_align(ctx, self.res_ty(op));
                let slot = self.slot(sz.max(16), 16);
                let sl = self.ty_leaves(opnds[0].get_type(ctx));
                for (x, &(o, _)) in xs.iter().zip(sl.iter()) {
                    self.b
                        .ins()
                        .store(MemFlagsData::trusted(), *x, slot, o as i32);
                }
                dts.iter()
                    .map(|(o, t)| {
                        self.b
                            .ins()
                            .load(*t, MemFlagsData::trusted(), slot, *o as i32)
                    })
                    .collect()
            };
            self.set(op, r);
        } else if is!(AllocaOp) && self.vars.contains_key(&op.deref(ctx).get_result(ctx, 0)) {
        } else if is!(LoadOp) && self.vars.contains_key(&opnds[0]) {
            let lv = self.ty_leaves(self.res_ty(op)).clone();
            let pv = self.ty_leaves(self.st.promoted[opnds[0]]).clone();
            let vars = self.vars[&opnds[0]].clone();
            let xs: Vals = vars.into_iter().map(|(var, _)| self.b.use_var(var)).collect();
            let r = self.convert_leaf_layout(xs, &pv, &lv);
            self.set(op, r);
        } else if is!(StoreOp) && self.vars.contains_key(&opnds[1]) {
            let vs = self.get(opnds[0]);
            let vars = self.vars[&opnds[1]].clone();
            let sl = self.ty_leaves(opnds[0].get_type(ctx)).clone();
            let pv = self.ty_leaves(self.st.promoted[opnds[1]]).clone();
            let vt: Vec<ClType> = vars.iter().map(|&(_, t)| t).collect();
            let pl: Vec<(u64, ClType)> = pv
                .iter()
                .copied()
                .zip(vt.iter().copied())
                .map(|((o, _), t)| (o, t))
                .collect();
            let vs = self.convert_leaf_layout(vs, &sl, &pl);
            // `-g`: a promoted alloca's variables live in what it stores.
            let group = self.st.dbg.as_deref().filter(|d| d.values).and_then(|d| d.alloca_decls.get(&opnds[1]).copied());
            let lv = group.map(|_| self.ty_leaves(self.st.promoted[opnds[1]]));
            let mut labels = Vec::new();
            for (k, (x, (var, _vt))) in vs.into_iter().zip(vars).enumerate() {
                let x = x;
                if let (Some(g), Some(lv)) = (group, &lv)
                    && let Some(&(o, t)) = lv.get(k)
                {
                    let d = self.st.dbg.as_deref().unwrap();
                    let mut pcs = Vec::new();
                    d.group_pieces(g, o, t.bytes() as u64, &mut pcs);
                    let mut tab = d.pieces.lock().unwrap();
                    for pc in pcs {
                        let id = tab.id(pc);
                        tab.labelled.insert(id);
                        labels.push((x, id));
                    }
                }
                self.b.def_var(var, x);
            }
            dbg_label(&mut self.b.func.dfg, &labels);
        } else if is!(AllocaOp) {
            let res = op.deref(ctx).get_result(ctx, 0);
            let (size, align) = self.st.allocas[res];
            // `PLIRON_ALIGN16_LOCAL=1` (default on x86-64; opt-in on AArch64 via
            // `PLIRON_ALIGN16_LOCAL_A64=1`): vector loads/stores emit unaligned
            // `vmovups`/`movdqu` (x86-64) or `ldr`/`str`/`ldp`/`stp` (AArch64),
            // and `plain_mf` never sets `aligned`. A non-escaping local alloca
            // with `align > 16` (e.g. `[__m256d; N]` or CubeCL's `hold_in_f32`
            // `<8 x f32>` scratch slot) gains nothing from the
            // `band(iadd(stack_addr, align-1), -align)` round-up in `slot`,
            // which hides it from `slotprom`, `loadfwd`, and `dse`.
            let align16_on = if self.st.target.is_x64() {
                pliron_cfg::env_is("PLIRON_ALIGN16_LOCAL", "1")
            } else if self.st.target.is_aarch64() {
                pliron_cfg::env_is("PLIRON_ALIGN16_LOCAL_A64", "1")
            } else {
                false
            };
            let align = if align16_on
                && align > 16
                && alloca_safe_align16(ctx, self.st, res)
            {
                16
            } else {
                align
            };
            // `-g`: tag a slot that holds variables with their decl group
            // (key = group + 1), so its frame offset can be found after
            // compilation. Over-aligned slots have no fixed frame offset.
            let key = self.st.dbg.as_deref().and_then(|d| {
                let g = *d.alloca_decls.get(&res)?;
                let ok = align <= 16 && d.groups[g as usize].iter().all(|&i| d.decls[i as usize].size == size);
                ok.then_some(g as u64 + 1)
            });
            let p = match key {
                Some(k) => {
                    self.dbg_slot_labels(res, k);
                    let ss = self.b.create_sized_stack_slot(StackSlotData::new_with_key(
                        StackSlotKind::ExplicitSlot,
                        size as u32,
                        align.max(1).trailing_zeros() as u8,
                        ir::StackSlotKey::new(k),
                    ));
                    self.b.ins().stack_addr(self.tcfg.pointer_type(), ss, 0)
                }
                None => self.slot(size, align),
            };
            self.set1(op, p);
        } else if is!(LoadOp) || is!(AtomicLoadOp) {
            let p = self.get1(opnds[0]);
            let atomic = is!(AtomicLoadOp);
            // Volatile accesses lose `notrap` in `plain_mf`, which is the
            // pass-level gate that keeps them from being folded, moved,
            // or removed. Bracketing them with `fence` never saved them
            // (the passes still folded through) and the fences — treated
            // as clobbering every non-isolated location — blocked LICM
            // and load forwarding for unrelated accesses.
            let mf = self.plain_mf(op);
            let r: Vals = self
                .ty_leaves(self.res_ty(op))
                .iter()
                .map(|&(o, t)| {
                    if atomic && t.is_float() {
                        let it = ClType::int(t.bits() as u16).unwrap();
                        let x = self.b.ins().atomic_load(it, MemFlagsData::trusted(), p);
                        self.b.ins().bitcast(t, MemFlagsData::new(), x)
                    } else if atomic {
                        self.b.ins().atomic_load(t, MemFlagsData::trusted(), p)
                    } else {
                        self.b.ins().load(t, mf, p, o as i32)
                    }
                })
                .collect();
            if r.len() == 1 && self.st.nonnull.contains(op) {
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::lower", tracing::Level::DEBUG)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::lower", "nndbg seed {} <- op {:?}", r[0], op)
                    };
                }
                self.nonnull.insert(r[0]);
            }
            // rustc's `range` on the load (`pliron_clif_opt::vfacts`)
            if r.len() == 1
                && *VFACTS_RANGE
                && let Some((st_, en)) = pliron_ir_opt::facts::load_range(ctx, op)
            {
                let ty = self.b.func.dfg.value_type(r[0]);
                if ty.is_int() && ty.bits() <= 64 {
                    self.vfacts.range.insert(r[0], (ty.bits(), st_ as u64, en as u64));
                }
            }
            if let Some(&reg) = self.st.frozen_loads.get(op) {
                for &v in &r {
                    if let Some(i) = self.b.func.dfg.value_def(v).inst() {
                        self.scoped.insert(i, reg);
                    }
                }
            }
            if self.st.invariant.contains(op) {
                for &v in &r {
                    if let Some(i) = self.b.func.dfg.value_def(v).inst() {
                        self.invariant.insert(i);
                    }
                }
            }
            self.set(op, r);
        } else if is!(StoreOp) || is!(AtomicStoreOp) {
            let vs = self.get(opnds[0]);
            let p = self.get1(opnds[1]);
            let lv = self.ty_leaves(opnds[0].get_type(ctx));
            let mf = self.plain_mf(op);
            // Volatile store: no `notrap`, so no pass may kill or move it
            // (see the LoadOp branch above) — no fence bracket needed.
            for (v, &(o, t)) in vs.into_iter().zip(lv.iter()) {
                if is!(AtomicStoreOp) {
                    let v = if t.is_float() {
                        let it = ClType::int(t.bits() as u16).unwrap();
                        self.b.ins().bitcast(it, MemFlagsData::new(), v)
                    } else {
                        v
                    };
                    let mut amf = MemFlagsData::trusted();
                    if self.st.target.is_x64()
                        && pliron_cfg::env_is("PLIRON_X64_ATOMIC_ORDER", "1")
                    {
                        if let Some(ast) = Operation::get_op::<AtomicStoreOp>(op, ctx) {
                            use pliron_llvm::attributes::AtomicOrderingAttr as AO;
                            if matches!(
                                ast.get_attr_llvm_st_ordering(ctx).as_deref(),
                                Some(AO::Monotonic | AO::Release)
                            ) {
                                amf.set_no_fence(true);
                            }
                        }
                    }
                    self.b.ins().atomic_store(amf, v, p);
                } else {
                    self.b.ins().store(mf, v, p, o as i32);
                }
            }
        } else if is!(AtomicRmwOp) {
            use cranelift_codegen::ir::AtomicRmwOp as R;
            let p = self.get1(opnds[0]);
            let v = self.get1(opnds[1]);
            use pliron_llvm::attributes::AtomicRmwKindAttr as KA;
            let kind = &self.st.rmw[op];
            if self.b.func.dfg.value_type(v).is_float()
                || matches!(kind, KA::FAdd | KA::FSub | KA::FMax | KA::FMin)
            {
                let r = self.float_rmw(kind.clone(), p, v);
                return self.set1(op, r);
            }
            let k = match self.st.rmw[op] {
                KA::Xchg => R::Xchg,
                KA::Add => R::Add,
                KA::Sub => R::Sub,
                KA::And => R::And,
                KA::Nand => R::Nand,
                KA::Or => R::Or,
                KA::Xor => R::Xor,
                KA::Max => R::Smax,
                KA::Min => R::Smin,
                KA::UMax => R::Umax,
                KA::UMin => R::Umin,
                _ => unreachable!(),
            };
            let t = self.b.func.dfg.value_type(v);
            let r = self.b.ins().atomic_rmw(t, MemFlagsData::trusted(), k, p, v);
            self.set1(op, r);
        } else if is!(AtomicCmpxchgOp) {
            let p = self.get1(opnds[0]);
            let c = self.get1(opnds[1]);
            let n = self.get1(opnds[2]);
            let old = self.b.ins().atomic_cas(MemFlagsData::trusted(), p, c, n);
            let ok = self.b.ins().icmp(IntCC::Equal, old, c);
            self.set(op, smallvec![old, ok]);
        } else if is!(FenceOp) {
            self.b.ins().fence();
        } else if is!(GetElementPtrOp) {
            self.lower_gep(op, opnds[0]);
        } else if is!(CallOp) {
            self.lower_call(op);
        } else if is!(CallIntrinsicOp) {
            self.lower_intrinsic(op, opnds);
        } else if is!(SelectOp) {
            let c = self.get(opnds[0]);
            let a = self.get(opnds[1]);
            let b = self.get(opnds[2]);
            let r = a
                .iter()
                .zip(b.iter())
                .enumerate()
                .map(|(i, (x, y))| {
                    let ci = if c.len() == 1 { c[0] } else { c[i] };
                    let vt = self.b.func.dfg.value_type(*x);
                    let ct = self.b.func.dfg.value_type(ci);
                    if vt.is_vector()
                        && !ct.is_vector()
                        && (self.st.target.is_wasm()
                            || (vt.bits() < 128 && !self.st.target.is_aarch64())
                            || (!self.st.target.is_aarch64()
                                && !crate::env_is("PLIRON_VSELECT_MASK", "1")))
                    {
                        // Safe fallback when `opts/pliron.isle`'s vector-select mask
                        // rewrite does not cover this target/width (`$I32X2` on x64,
                        // or wasm/x64 where `PLIRON_VSELECT_MASK` is off).
                        let lt = vt.lane_type();
                        let mut acc = self.b.ins().iconst(lt.as_int(), 0);
                        if lt.is_float() {
                            acc = self.b.ins().bitcast(lt, ir::MemFlagsData::new(), acc);
                        }
                        let mut vec = self.b.ins().splat(vt, acc);
                        for lane in 0..vt.lane_count() {
                            let lx = self.b.ins().extractlane(*x, lane as u8);
                            let ly = self.b.ins().extractlane(*y, lane as u8);
                            let lv = self.b.ins().select(ci, lx, ly);
                            vec = self.b.ins().insertlane(vec, lv, lane as u8);
                        }
                        vec
                    } else {
                        self.b.ins().select(ci, *x, *y)
                    }
                })
                .collect();
            self.set(op, r);
        } else if is!(ExtractValueOp) {
            let idx = Operation::get_op::<ExtractValueOp>(op, ctx)
                .unwrap()
                .indices(ctx);
            let (s, n, _) = leaf_range(ctx, opnds[0].get_type(ctx), &idx);
            let a = self.get(opnds[0]);
            self.set(op, a[s..s + n].into());
        } else if is!(InsertValueOp) {
            let idx = Operation::get_op::<InsertValueOp>(op, ctx)
                .unwrap()
                .indices(ctx);
            let (s, n, _) = leaf_range(ctx, opnds[0].get_type(ctx), &idx);
            let mut a = self.get(opnds[0]);
            let v = self.get(opnds[1]);
            a.drain(s..s + n);
            a.insert_many(s, v);
            self.set(op, a);
        } else if is!(ExtractElementOp) {
            let a = self.get(opnds[0]);
            let vt = self.b.func.dfg.value_type(a[0]);
            let r = if vt.is_vector() {
                let et = self.ty_leaves(self.res_ty(op))[0].1;
                match self.const_int(opnds[1]) {
                    Some(i) => {
                        let n = vt.lane_count() as i128;
                        let lane = (i % n) as u8;
                        let mut cur = a[(i / n) as usize];
                        let mut folded = None;
                        if crate::env_is("PLIRON_VSPLAT", "1") {
                            for _ in 0..8 {
                                let c = self.b.func.dfg.resolve_aliases(cur);
                                let Some(inst) = self.b.func.dfg.value_def(c).inst() else {
                                    break;
                                };
                                match self.b.func.dfg.insts[inst] {
                                    ir::InstructionData::TernaryImm8 {
                                        opcode: ir::Opcode::Insertlane,
                                        args: [base, elem],
                                        imm,
                                    } => {
                                        if imm == lane {
                                            folded = Some(elem);
                                            break;
                                        }
                                        cur = base;
                                    }
                                    ir::InstructionData::Unary {
                                        opcode: ir::Opcode::Splat,
                                        arg,
                                    } => {
                                        folded = Some(arg);
                                        break;
                                    }
                                    ir::InstructionData::Unary {
                                        opcode: ir::Opcode::FvpromoteF16Lo | ir::Opcode::FvpromoteF16Hi,
                                        arg,
                                    } => {
                                        let base_lane = if matches!(
                                            self.b.func.dfg.insts[inst].opcode(),
                                            ir::Opcode::FvpromoteF16Hi
                                        ) {
                                            lane + 4
                                        } else {
                                            lane
                                        };
                                        let mut hcur = arg;
                                        for _ in 0..8 {
                                            let hc = self.b.func.dfg.resolve_aliases(hcur);
                                            let Some(hi) = self.b.func.dfg.value_def(hc).inst() else {
                                                break;
                                            };
                                            match self.b.func.dfg.insts[hi] {
                                                ir::InstructionData::TernaryImm8 {
                                                    opcode: ir::Opcode::Insertlane,
                                                    args: [hb, he],
                                                    imm: hl,
                                                } => {
                                                    if hl == base_lane {
                                                        folded = Some(self.b.ins().fpromote(vt.lane_type(), he));
                                                        break;
                                                    }
                                                    hcur = hb;
                                                }
                                                ir::InstructionData::Unary {
                                                    opcode: ir::Opcode::Splat,
                                                    arg: hs,
                                                } => {
                                                    folded = Some(self.b.ins().fpromote(vt.lane_type(), hs));
                                                    break;
                                                }
                                                _ => break,
                                            }
                                        }
                                        break;
                                    }
                                    _ => break,
                                }
                            }
                        }
                        let x = folded.unwrap_or_else(|| {
                            self.b.ins().extractlane(a[(i / n) as usize], lane)
                        });
                        self.as_lane(x, et)
                    }
                    None => {
                        let (p, es, mf) = self.spill_vec(opnds[0], &a);
                        let addr = self.dyn_index(p, opnds[1], es, false);
                        self.b.ins().load(et, mf, addr, 0)
                    }
                }
            } else {
                match self.const_int(opnds[1]) {
                    Some(i) => a[i as usize],
                    None => {
                        let (p, es, mf) = self.spill_vec(opnds[0], &a);
                        let addr = self.dyn_index(p, opnds[1], es, false);
                        let t = self.b.func.dfg.value_type(a[0]);
                        self.b.ins().load(t, mf, addr, 0)
                    }
                }
            };
            self.set1(op, r);
        } else if is!(InsertElementOp) {
            let mut a = self.get(opnds[0]);
            let e = self.get1(opnds[1]);
            let vt = self.b.func.dfg.value_type(a[0]);
            if vt.is_vector() {
                match self.const_int(opnds[2]) {
                    Some(i) => {
                        let n = vt.lane_count() as i128;
                        let j = (i / n) as usize;
                        let e = self.as_lane(e, vt.lane_type());
                        a[j] = self.b.ins().insertlane(a[j], e, (i % n) as u8);
                    }
                    None => {
                        let (p, es, mf) = self.spill_vec(opnds[0], &a);
                        let addr = self.dyn_index(p, opnds[2], es, false);
                        self.b.ins().store(mf, e, addr, 0);
                        for (j, x) in a.iter_mut().enumerate() {
                            let o = (j as u32 * vt.bytes()) as i32;
                            *x = self.b.ins().load(vt, mf, p, o);
                        }
                    }
                }
                return self.set(op, a);
            }
            match self.const_int(opnds[2]) {
                Some(i) => a[i as usize] = e,
                None => {
                    let (p, es, mf) = self.spill_vec(opnds[0], &a);
                    let addr = self.dyn_index(p, opnds[2], es, false);
                    self.b.ins().store(mf, e, addr, 0);
                    let t = self.b.func.dfg.value_type(a[0]);
                    for (i, x) in a.iter_mut().enumerate() {
                        *x = self.b.ins().load(
                            t,
                            mf,
                            p,
                            (i as u64 * es) as i32,
                        );
                    }
                }
            }
            self.set(op, a);
        } else if is!(ConstantOp) || is!(AddressOfOp) {
            // Values come from `st.consts` (filled by `scan::scan`) at each use.
        } else if let Some(a) = Operation::get_op::<InlineAsmOp>(op, self.ctx) {
            // Operand-free spin hints (cubecl's `pause`/`yield`) have no
            // observable effect; anything else must go through rsasm.
            let t = String::from(
                a.get_attr_llvm_inline_asm_template(self.ctx)
                    .unwrap()
                    .clone(),
            );
            assert!(
                opnds.is_empty() && matches!(t.trim(), "" | "pause" | "yield" | "isb"),
                "pliron->cranelift: unsupported inline asm {t:?}"
            );
        } else if is!(UndefOp) || is!(PoisonOp) || is!(ZeroOp) {
            let is_zero = is!(ZeroOp);
            let r: Vals = self
                .ty_leaves(self.res_ty(op))
                .iter()
                .map(|&(_, t)| {
                    if is_zero {
                        self.iconst_any(t, 0)
                    } else {
                        self.undef_any(t)
                    }
                })
                .collect();
            if !is_zero {
                self.undef.extend(r.iter().copied());
            }
            self.set(op, r);
        } else {
            panic!("pliron->cranelift: unsupported op {}", Operation::get_opid(op, ctx));
        }
    }

    fn slot(&mut self, size: u64, align: u64) -> ir::Value {
        // Cranelift frames are only 16-byte aligned; over-allocate and round up.
        let align = align.max(1);
        let over = if align > 16 { align } else { 0 };
        let ss = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (size + over) as u32,
            align.min(16).trailing_zeros() as u8,
        ));
        let p = self.b.ins().stack_addr(self.tcfg.pointer_type(), ss, 0);
        if over == 0 {
            return p;
        }
        let p = self.b.ins().iadd_imm_u(p, align as i64 - 1);
        self.b.ins().band_imm_s(p, -(align as i64))
    }

    /// Copy a static 32-byte two-source shuffle through memory. `ap` and
    /// `bp` each point at one contiguous 32-byte input image. This is the
    /// correctness floor for masks that none of the AVX2 immediate permute
    /// patterns below recognize; recognized hot shapes never take this path.
    fn shuffle256_memory(
        &mut self,
        ap: ir::Value,
        bp: ir::Value,
        mask: &[u8; 32],
        rts: &[(u64, ClType)],
    ) -> Vals {
        let cap16 = self.spill_vec_cap16(32);
        let mf = if cap16 {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::trusted()
        };
        let out = self.slot(32, if cap16 { 16 } else { 32 });
        let coalesce = crate::env_is("PLIRON_VSHUF256_SPLIT", "1");
        let mut j = 0usize;
        while j < 32 {
            let m = mask[j];
            debug_assert!(m < 64, "256-bit shuffle byte index out of range");
            let is_b = m >= 32;
            let base = if is_b { bp } else { ap };
            let off = if is_b { m - 32 } else { m };
            let (width, ty) = if coalesce {
                let can_run = |w: usize| -> bool {
                    j + w <= 32
                        && (off as usize) + w <= 32
                        && (1..w).all(|k| mask[j + k] == m + k as u8)
                };
                if self.vec128 && can_run(16) {
                    (16, clt::I8X16)
                } else if can_run(8) {
                    (8, clt::I64)
                } else if can_run(4) {
                    (4, clt::I32)
                } else if can_run(2) {
                    (2, clt::I16)
                } else {
                    (1, clt::I8)
                }
            } else {
                (1, clt::I8)
            };
            let x = self.b.ins().load(ty, mf, base, off as i32);
            self.b.ins().store(mf, x, out, j as i32);
            j += width;
        }
        rts.iter()
            .map(|&(o, t)| {
                self.b
                    .ins()
                    .load(t, MemFlagsData::trusted(), out, o as i32)
            })
            .collect()
    }

    /// Lower a 256-bit `pliron.vshuffle.<64 hex>` directly on two 128-bit
    /// halves (`[a0, a1]`, `[b0, b1]`) with zero stack traffic when each
    /// 16-byte output half draws from at most two of the four input halves
    /// (covering all of AVX's `vperm2f128`, `vunpckl/hpd`, `vpermilpd`,
    /// `vblendpd`, `vmovddup`, `vinsertf128`, and 128-bit-half-pair ops).
    fn shuffle256_split_halves(
        &mut self,
        a: &[ir::Value],
        b: &[ir::Value],
        mask: &[u8; 32],
        rts: &[(u64, ClType)],
    ) -> Option<Vals> {
        if !self.vec128 || a.len() != 2 || b.len() != 2 || rts.len() != 2 {
            return None;
        }
        let srcs = [a[0], a[1], b[0], b[1]];
        if srcs.iter().any(|&v| self.b.func.dfg.value_type(v).bits() != 128)
            || rts.iter().any(|&(_, t)| t.bits() != 128)
        {
            return None;
        }
        let is_x64 = !self.wasm
            && matches!(
                self.m.isa().triple().architecture,
                target_lexicon::Architecture::X86_64
            );
        enum HalfPlan {
            Copy(usize),
            Shuffle(usize, usize, [u8; 16]),
        }
        let mut plans = Vec::with_capacity(2);
        for h in 0..2 {
            let chunk = &mask[16 * h..16 * h + 16];
            let mut halves = [u8::MAX; 2];
            let mut nh = 0usize;
            for &m in chunk {
                if m >= 64 {
                    return None;
                }
                let src_h = m / 16;
                if !halves[..nh].contains(&src_h) {
                    if nh == 2 {
                        return None;
                    }
                    halves[nh] = src_h;
                    nh += 1;
                }
            }
            if nh == 1 {
                let s = halves[0] as usize;
                let base = halves[0] * 16;
                if (0..16).all(|k| chunk[k] == base + k as u8) {
                    plans.push(HalfPlan::Copy(s));
                    continue;
                }
            }
            let s0 = halves[0];
            let s1 = if nh == 2 { halves[1] } else { s0 };
            let mut sub = [0u8; 16];
            for k in 0..16 {
                let m = chunk[k];
                sub[k] = if m / 16 == s0 {
                    m % 16
                } else {
                    16 + (m % 16)
                };
            }
            if is_x64 && !self.fn_has_ssse3 && !sse2_native_shuffle(&sub) {
                return None;
            }
            plans.push(HalfPlan::Shuffle(s0 as usize, s1 as usize, sub));
        }
        let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
        let mut out = Vals::new();
        for (h, plan) in plans.into_iter().enumerate() {
            let rt = rts[h].1;
            let v = match plan {
                HalfPlan::Copy(s) => {
                    let sv = srcs[s];
                    if self.b.func.dfg.value_type(sv) == rt {
                        sv
                    } else {
                        self.b.ins().bitcast(rt, mf, sv)
                    }
                }
                HalfPlan::Shuffle(s0, s1, sub) => {
                    let a8 = if self.b.func.dfg.value_type(srcs[s0]) == clt::I8X16 {
                        srcs[s0]
                    } else {
                        self.b.ins().bitcast(clt::I8X16, mf, srcs[s0])
                    };
                    let b8 = if self.b.func.dfg.value_type(srcs[s1]) == clt::I8X16 {
                        srcs[s1]
                    } else {
                        self.b.ins().bitcast(clt::I8X16, mf, srcs[s1])
                    };
                    let imm = self
                        .b
                        .func
                        .dfg
                        .immediates
                        .push(ir::ConstantData::from(&sub[..]));
                    let s = self.b.ins().shuffle(a8, b8, imm);
                    if rt == clt::I8X16 {
                        s
                    } else {
                        self.b.ins().bitcast(rt, mf, s)
                    }
                }
            };
            out.push(v);
        }
        Some(out)
    }

    /// One native 256-bit immediate shuffle. Recognize the AVX2 forms that
    /// matter in practice before falling back to a byte-accurate memory
    /// implementation: `vperm2i128`, `vpermq`, lane-local `vpshufd`,
    /// per-lane `vpalignr`, and one/two-source lane-local `vpshufb`.
    fn vshuffle256(&mut self, hex: &str, a: &[ir::Value], rt: ClType) -> ir::Value {
        let mut mask = shuffle256_mask(hex);
        // One-source portable shuffles pass the same SSA vector twice. Use
        // first-source numbering for them; this also exposes the vpermq and
        // vpshufd patterns below.
        if a[0] == a[1] {
            for m in &mut mask {
                if *m >= 32 {
                    *m -= 32;
                }
            }
        }
        let finish = |s: &mut Self, t: ClType, x: ir::Value| {
            if t == rt { x } else { s.bitcast_to(rt, x) }
        };

        // Identity (check before `halfsel`, which would emit `vperm2i128 0x10`/`0x32`).
        if (0..32).all(|k| mask[k] == k as u8) {
            let t = self.b.func.dfg.value_type(a[0]);
            return finish(self, t, a[0]);
        }
        if (0..32).all(|k| mask[k] == 32 + k as u8) {
            let t = self.b.func.dfg.value_type(a[1]);
            return finish(self, t, a[1]);
        }

        // vperm2i128 (or AVX1 vperm2f128 via lower.isle): each output 16-byte
        // half is one complete 16-byte input half. Bits 0/1 select the low half
        // and bits 4/5 the high half.
        let halfsel = |h: usize| {
            let base = mask[16 * h];
            if base % 16 == 0
                && base < 64
                && (1..16).all(|k| mask[16 * h + k] == base + k as u8)
            {
                Some(base / 16)
            } else {
                None
            }
        };
        if let (Some(lo), Some(hi)) = (halfsel(0), halfsel(1)) {
            let x = if self.b.func.dfg.value_type(a[0]) == clt::I64X4 {
                a[0]
            } else {
                self.bitcast_to(clt::I64X4, a[0])
            };
            let y = if self.b.func.dfg.value_type(a[1]) == clt::I64X4 {
                a[1]
            } else {
                self.bitcast_to(clt::I64X4, a[1])
            };
            let imm = lo | (hi << 4);
            let r = self.b.ins().x86_vperm2i128(x, y, imm);
            return finish(self, clt::I64X4, r);
        }

        // AVX1 vblendpd: each 64-bit lane keeps its own position from a or b.
        let mut blend_imm = 0u8;
        let is_blendpd = (0..4).all(|q| {
            let base = mask[8 * q];
            if base == (8 * q) as u8 {
                (1..8).all(|k| mask[8 * q + k] == base + k as u8)
            } else if base == (32 + 8 * q) as u8 {
                blend_imm |= 1 << q;
                (1..8).all(|k| mask[8 * q + k] == base + k as u8)
            } else {
                false
            }
        });
        if is_blendpd {
            let x = if self.b.func.dfg.value_type(a[0]) == clt::I64X4 {
                a[0]
            } else {
                self.bitcast_to(clt::I64X4, a[0])
            };
            let y = if self.b.func.dfg.value_type(a[1]) == clt::I64X4 {
                a[1]
            } else {
                self.bitcast_to(clt::I64X4, a[1])
            };
            let r = self.b.ins().x86_vblendpd_imm(x, y, blend_imm);
            return finish(self, clt::I64X4, r);
        }

        // AVX1 vshufpd: per 128-bit half, output lane 0 comes from first operand
        // and output lane 1 comes from second operand (or both from one operand
        // when self-shuffling: vmovddup, vpermilpd, swap).
        let qword_src = |q: usize| -> Option<(bool, usize, u8)> {
            let base = mask[8 * q];
            if base >= 64 || base % 8 != 0 || !(1..8).all(|k| mask[8 * q + k] == base + k as u8) {
                return None;
            }
            let src_b = base >= 32;
            let g = (base % 32) / 8;
            Some((src_b, (g / 2) as usize, g % 2))
        };
        if let (Some(q0), Some(q1), Some(q2), Some(q3)) =
            (qword_src(0), qword_src(1), qword_src(2), qword_src(3))
        {
            if q0.1 == 0 && q1.1 == 0 && q2.1 == 1 && q3.1 == 1 {
                let s0 = if q0.0 == q2.0 {
                    Some(q0.0)
                } else {
                    None
                };
                let s1 = if q1.0 == q3.0 {
                    Some(q1.0)
                } else {
                    None
                };
                if let (Some(b0), Some(b1)) = (s0, s1) {
                    let x0 = if b0 { a[1] } else { a[0] };
                    let x1 = if b1 { a[1] } else { a[0] };
                    let x = if self.b.func.dfg.value_type(x0) == clt::I64X4 {
                        x0
                    } else {
                        self.bitcast_to(clt::I64X4, x0)
                    };
                    let y = if self.b.func.dfg.value_type(x1) == clt::I64X4 {
                        x1
                    } else {
                        self.bitcast_to(clt::I64X4, x1)
                    };
                    let imm = q0.2 | (q1.2 << 1) | (q2.2 << 2) | (q3.2 << 3);
                    let r = self.b.ins().x86_vshufpd_imm(x, y, imm);
                    return finish(self, clt::I64X4, r);
                }
            }
        }

        // vpermq: an arbitrary qword permutation of one 256-bit input (AVX2).
        let mut qsels = [0u8; 4];
        let is_permq = self.fn_has_avx2
            && (0..4).all(|q| {
                let base = mask[8 * q];
                if base >= 32 || base % 8 != 0 {
                    return false;
                }
                if !(1..8).all(|k| mask[8 * q + k] == base + k as u8) {
                    return false;
                }
                qsels[q] = base / 8;
                true
            });
        if is_permq {
            let x = if self.b.func.dfg.value_type(a[0]) == clt::I64X4 {
                a[0]
            } else {
                self.bitcast_to(clt::I64X4, a[0])
            };
            let imm = qsels[0] | (qsels[1] << 2) | (qsels[2] << 4) | (qsels[3] << 6);
            let r = self.b.ins().x86_vpermq_imm(x, imm);
            return finish(self, clt::I64X4, r);
        }

        // vpshufd: the same four-dword permutation independently in each
        // 128-bit half, sourced only from the first input.
        let mut dsels = [u8::MAX; 4];
        let is_pshufd = self.fn_has_avx2
            && (0..8).all(|d| {
            let base = mask[4 * d];
            if base >= 32 || base % 4 != 0 {
                return false;
            }
            if !(1..4).all(|k| mask[4 * d + k] == base + k as u8) {
                return false;
            }
            let g = base / 4;
            let (h, p) = (d / 4, d % 4);
            if g / 4 != h as u8 {
                return false;
            }
            let sel = g % 4;
            if dsels[p] == u8::MAX {
                dsels[p] = sel;
                true
            } else {
                dsels[p] == sel
            }
        });
        if is_pshufd {
            let x = if self.b.func.dfg.value_type(a[0]) == clt::I32X8 {
                a[0]
            } else {
                self.bitcast_to(clt::I32X8, a[0])
            };
            let imm = dsels[0] | (dsels[1] << 2) | (dsels[2] << 4) | (dsels[3] << 6);
            let r = self.b.ins().x86_vpshufd_imm(x, imm);
            return finish(self, clt::I32X8, r);
        }

        let a8 = if self.b.func.dfg.value_type(a[0]) == clt::I8X32 {
            a[0]
        } else {
            self.bitcast_to(clt::I8X32, a[0])
        };
        let b8 = if self.b.func.dfg.value_type(a[1]) == clt::I8X32 {
            a[1]
        } else {
            self.bitcast_to(clt::I8X32, a[1])
        };

        // vpalignr: per 128-bit lane, output is low[imm..15] followed by
        // high[0..imm-1]. Try both assignments of the shuffle sources to the
        // low/high machine operands.
        let fits_alignr = |low_is_a: bool, n: u8| {
            (0..2).all(|h| {
                (0..16).all(|j| {
                    let pos = j + n as usize;
                    let (src, off) = if pos < 16 {
                        (low_is_a, pos)
                    } else {
                        (!low_is_a, pos - 16)
                    };
                    let base = if src { 0 } else { 32 } + 16 * h;
                    mask[16 * h + j] as usize == base + off
                })
            })
        };
        let mut alignr = None;
        'alignr: for low_is_a in [false, true] {
            for n in 1..16u8 {
                if fits_alignr(low_is_a, n) {
                    alignr = Some((low_is_a, n));
                    break 'alignr;
                }
            }
        }
        if let Some((low_is_a, n)) = alignr.filter(|_| self.fn_has_avx2) {
            let (hi, lo) = if low_is_a { (b8, a8) } else { (a8, b8) };
            let r = self.b.ins().x86_vpalignr(hi, lo, n);
            return finish(self, clt::I8X32, r);
        }

        // Lane-local byte shuffle: each output 128-bit half reads only the
        // corresponding half of either input. Two vpshufb invocations with
        // high-bit-zeroing masks cover mixed two-source cases; a single one
        // suffices when only one source is used.
        let mut mask_a = [0x80u8; 32];
        let mut mask_b = [0x80u8; 32];
        let mut use_a = false;
        let mut use_b = false;
        let lane_local = (0..32).all(|j| {
            let m = mask[j];
            if m >= 64 || (m % 32) / 16 != (j / 16) as u8 {
                return false;
            }
            if m < 32 {
                mask_a[j] = m % 16;
                use_a = true;
            } else {
                mask_b[j] = m % 16;
                use_b = true;
            }
            true
        });
        if lane_local && self.fn_has_avx2 {
            let shuf = |s: &mut Self, x: ir::Value, cm: &[u8; 32]| {
                let c = s.b.func.dfg.constants.insert(cm.as_slice().into());
                let cmv = s.b.ins().vconst(clt::I8X32, c);
                s.b.ins().x86_pshufb(x, cmv)
            };
            let r = match (use_a, use_b) {
                (true, false) => shuf(self, a8, &mask_a),
                (false, true) => shuf(self, b8, &mask_b),
                (true, true) => {
                    let x = shuf(self, a8, &mask_a);
                    let y = shuf(self, b8, &mask_b);
                    self.b.ins().bor(x, y)
                }
                (false, false) => unreachable!(),
            };
            return finish(self, clt::I8X32, r);
        }

        // Correctness floor for a fully general cross-lane byte shuffle.
        // This path is deliberately simple; the recognized shapes above cover
        // the x86 intrinsic and common portable-SIMD forms.
        let ta = self.b.func.dfg.value_type(a[0]);
        let tb = self.b.func.dfg.value_type(a[1]);
        let cap16 = self.spill_vec_cap16(32);
        let mf = if cap16 {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::trusted()
        };
        let al = if cap16 { 16 } else { 32 };
        let ap = self.slot(32, al);
        let bp = self.slot(32, al);
        self.b.ins().store(mf, a[0], ap, 0);
        self.b.ins().store(mf, a[1], bp, 0);
        debug_assert_eq!(ta.bytes(), 32);
        debug_assert_eq!(tb.bytes(), 32);
        let layout = [(0, rt)];
        self.shuffle256_memory(ap, bp, &mask, &layout)[0]
    }

    /// A `pliron.v*` op on vectors split into several native parts.
    fn split_vec_op(&mut self, op: Ptr<Operation>, name: &str, opnds: &[Value], k: usize) {
        let ops: Vec<Vals> = opnds.iter().map(|v| self.get(*v)).collect();
        let part = |j: usize| -> Vec<ir::Value> {
            ops.iter()
                .map(|x| if x.len() == 1 { x[0] } else { x[j] })
                .collect()
        };
        if name == "pliron.vconcat" && ops[0].len() == 1 && ops[1].len() == 1 && k == 2 {
            return self.set(op, smallvec::smallvec![ops[0][0], ops[1][0]]);
        }
        if name == "pliron.vextract_lo" && ops[0].len() == 2 && k == 2 {
            return self.set(op, smallvec::smallvec![ops[0][0]]);
        }
        if name == "pliron.vextract_hi" && ops[0].len() == 2 && k == 2 {
            return self.set(op, smallvec::smallvec![ops[0][1]]);
        }
        if let Some(hex) = name.strip_prefix("pliron.vshuffle.") {
            if hex.len() == 64 {
                let mask = shuffle256_mask(hex);
                let rts = self.ty_leaves(self.res_ty(op));
                if crate::env_is("PLIRON_VSHUF256_SPLIT", "1")
                    && let Some(r) = self.shuffle256_split_halves(&ops[0], &ops[1], &mask, &rts)
                {
                    return self.set(op, r);
                }
                let (ap, _, _) = self.spill_vec(opnds[0], &ops[0]);
                let (bp, _, _) = self.spill_vec(opnds[1], &ops[1]);
                let r = self.shuffle256_memory(ap, bp, &mask, &rts);
                return self.set(op, r);
            }
        }
        if name == "pliron.vswizzle" {
            // Cross-lane fallback when the type stayed split: perform the
            // index math in memory. The wide path below is one vpermd/vpermps;
            // this path is only the correctness floor for types another op
            // made ineligible for ymm.
            let data = &ops[0];
            let idxv = &ops[1];
            let (dp, es, mf) = self.spill_vec(opnds[0], data);
            let (ip, ies, imf) = self.spill_vec(opnds[1], idxv);
            let rts = self.ty_leaves(self.res_ty(op));
            let rt0 = rts[0].1;
            let et = rt0.lane_type();
            let lanes_per_leaf = rt0.lane_count() as u64;
            let lanes = lanes_per_leaf * rts.len() as u64;
            assert!(lanes.is_power_of_two(), "vswizzle lane count must be a power of two");
            let it = self.b.func.dfg.value_type(idxv[0]).lane_type();
            let mut out = Vals::new();
            for (leaf, &(_, rt)) in rts.iter().enumerate() {
                let z = self.b.func.dfg.constants.insert(vec![0u8; rt.bytes() as usize].into());
                let mut v = self.b.ins().vconst(rt, z);
                for l in 0..rt.lane_count() as u64 {
                    let j = leaf as u64 * lanes_per_leaf + l;
                    let mut ix = self.b.ins().load(it, imf, ip, (j * ies) as i32);
                    ix = self.b.ins().band_imm_u(ix, (lanes - 1) as i64);
                    ix = self.resize(ix, self.tcfg.pointer_type(), false);
                    let off = self.b.ins().imul_imm_s(ix, es as i64);
                    let addr = self.b.ins().iadd(dp, off);
                    let x = self.b.ins().load(et, mf, addr, 0);
                    v = self.b.ins().insertlane(v, x, l as u8);
                }
                out.push(v);
            }
            return self.set(op, out);
        }
        if name == "pliron.vhigh_bits" {
            let rt = self.ty_leaves(self.res_ty(op))[0].1;
            let mut acc: Option<ir::Value> = None;
            let mut sh = 0;
            for j in 0..k {
                let x = part(j)[0];
                let x = self.sign_source(x);
                let m = self.vhigh_bits(x);
                let m = if sh > 0 {
                    let s = self.b.ins().iconst(clt::I32, sh);
                    self.b.ins().ishl(m, s)
                } else {
                    m
                };
                sh += self.b.func.dfg.value_type(x).lane_count() as i64;
                acc = Some(acc.map_or(m, |a| self.b.ins().bor(a, m)));
            }
            let r = self.resize(acc.unwrap(), rt, false);
            return self.set1(op, r);
        }
        let rts = self.ty_leaves(self.res_ty(op));
        let r: Vals = (0..k)
            .map(|j| self.vec_op(name, &part(j), rts[j].1))
            .collect();
        self.set(op, r);
    }

    /// aarch64's `vhigh_bits` ISLE covers only 128-bit vectors — for a
    /// 64-bit input, SWAR the sign bits out of a scalar bitcast instead:
    /// `(x & lane_msbs) * magic >> (64 - lanes)` packs each lane's top
    /// bit into the low bits, the same movemask multiply NEON targets
    /// use for `u8x8`.
    fn vhigh_bits(&mut self, x: ir::Value) -> ir::Value {
        let ty = self.b.func.dfg.value_type(x);
        if !ty.is_vector() {
            // 1-lane vectors flatten to their scalar lane type.
            let s = self.b.ins().ushr_imm_u(x, ty.bits() as i64 - 1);
            return self.resize(s, clt::I32, false);
        }
        if ty.bits() != 64 {
            return self.b.ins().vhigh_bits(clt::I32, x);
        }
        let s = self.bitcast_to(clt::I64, x);
        let l = ty.lane_bits() as u64;
        let m = if l == 64 {
            self.b.ins().ushr_imm_u(s, 63)
        } else {
            let msbs = (u64::MAX / ((1u64 << l) - 1)) << (l - 1);
            let n = 64 / l;
            // Magic bit j places lane i's sign bit at (64-n)+i.
            let magic: u64 = (0..n)
                .map(|i| 1u64 << (65 - l - n - (l - 1) * i))
                .fold(0, |a, b| a | b);
            let m = self.b.ins().band_imm_u(s, msbs as i64);
            let m = self.b.ins().imul_imm_u(m, magic as i64);
            self.b.ins().ushr_imm_u(m, (64 - n) as i64)
        };
        self.b.ins().ireduce(clt::I32, m)
    }

    /// `vhigh_bits(icmp slt y, 0)` reads the same sign bits as `vhigh_bits(y)`.
    fn sign_source(&self, x: ir::Value) -> ir::Value {
        let dfg = &self.b.func.dfg;
        let Some(d) = dfg.value_def(x).inst() else {
            return x;
        };
        let ir::InstructionData::IntCompare { cond, args, .. } = dfg.insts[d] else {
            return x;
        };
        if cond != ir::condcodes::IntCC::SignedLessThan
            || dfg.value_type(args[0]).lane_bits() != dfg.value_type(x).lane_bits()
        {
            return x;
        }
        let zero = dfg
            .value_def(args[1])
            .inst()
            .is_some_and(|z| match dfg.insts[z] {
                ir::InstructionData::UnaryConst {
                    opcode: ir::Opcode::Vconst,
                    constant_handle,
                } => dfg
                    .constants
                    .get(constant_handle)
                    .as_slice()
                    .iter()
                    .all(|&b| b == 0),
                _ => false,
            });
        if zero { args[0] } else { x }
    }

    /// One native `pliron.v*` op; `rt` is the (part) result type.
    fn vec_op(&mut self, name: &str, a: &[ir::Value], rt: ClType) -> ir::Value {
        match name {
            "pliron.vsplat" => {
                let t = rt;
                // 1-lane vectors flatten to their scalar lane type.
                if t.is_vector() {
                    if t.lane_type() == clt::F16 && self.st.target.is_x64() {
                        let i = self.bitcast_to(clt::I16, a[0]);
                        let iv = clt::I16.by(t.lane_count()).unwrap();
                        let v = self.b.ins().splat(iv, i);
                        self.bitcast_to(t, v)
                    } else {
                        self.b.ins().splat(t, a[0])
                    }
                } else {
                    self.resize(a[0], t, false)
                }
            }
            "pliron.vconcat" => {
                let lo = if self.b.func.dfg.value_type(a[0]) == clt::I64X2 {
                    a[0]
                } else {
                    self.bitcast_to(clt::I64X2, a[0])
                };
                let hi = if self.b.func.dfg.value_type(a[1]) == clt::I64X2 {
                    a[1]
                } else {
                    self.bitcast_to(clt::I64X2, a[1])
                };
                let r = self.b.ins().x86_vconcat128(lo, hi);
                if rt == clt::I64X4 {
                    r
                } else {
                    self.bitcast_to(rt, r)
                }
            }
            "pliron.vextract_lo" | "pliron.vextract_hi" => {
                let v = if self.b.func.dfg.value_type(a[0]) == clt::I64X4 {
                    a[0]
                } else {
                    self.bitcast_to(clt::I64X4, a[0])
                };
                let imm = u8::from(name == "pliron.vextract_hi");
                let r = self.b.ins().x86_vextract128(v, imm);
                if rt == clt::I64X2 {
                    r
                } else {
                    self.bitcast_to(rt, r)
                }
            }
            "pliron.vhigh_bits" => {
                let t = rt;
                let x = self.sign_source(a[0]);
                let m = self.vhigh_bits(x);
                self.resize(m, t, false)
            }
            "pliron.vbitselect" => {
                pliron_clif_opt::vecsel::vbitselect(&mut self.b, a[0], a[1], a[2])
            }
            n if n.starts_with("pliron.vcmp.") => {
                let (p, k) = n["pliron.vcmp.".len()..].split_once('.').unwrap();
                pliron_clif_opt::vecsel::vcmp(&mut self.b, p, k, a[0], a[1], rt)
            }
            // Vector shifted by one scalar amount (`src/simd.rs` splats).
            "pliron.vshl" => self.b.ins().ishl(a[0], a[1]),
            "pliron.vshr.u" => self.b.ins().ushr(a[0], a[1]),
            "pliron.vshr.s" => self.b.ins().sshr(a[0], a[1]),
            // Native x86 / portable SIMD ops mapped directly to Cranelift vector insts.
            "pliron.vpshufb" => self.b.ins().x86_pshufb(a[0], a[1]),
            "pliron.vpclmulqdq" => {
                let (x, y) = (a[0], a[1]);
                if let Some(k) = self.iconst_i64(a[2]) {
                    self.b.ins().x86_pclmulqdq(x, y, (k & 0x11) as u8)
                } else {
                    let p00 = self.b.ins().x86_pclmulqdq(x, y, 0x00);
                    let p01 = self.b.ins().x86_pclmulqdq(x, y, 0x01);
                    let p10 = self.b.ins().x86_pclmulqdq(x, y, 0x10);
                    let p11 = self.b.ins().x86_pclmulqdq(x, y, 0x11);
                    let m0 = self.b.ins().iconst(clt::I8, 1);
                    let m4 = self.b.ins().iconst(clt::I8, 0x10);
                    let b0 = self.b.ins().band(a[2], m0);
                    let b4 = self.b.ins().band(a[2], m4);
                    let lo = self.b.ins().select(b0, p01, p00);
                    let hi = self.b.ins().select(b0, p11, p10);
                    self.b.ins().select(b4, hi, lo)
                }
            }
            "pliron.vsha256rnds2" => self.b.ins().x86_sha256rnds2(a[0], a[1], a[2]),
            "pliron.vsha256msg1" => self.b.ins().x86_sha256msg1(a[0], a[1]),
            "pliron.vsha256msg2" => self.b.ins().x86_sha256msg2(a[0], a[1]),
            "pliron.vswizzle" => self.b.ins().vswizzle(a[0], a[1]),
            // aarch64 cryptographic extension ops (`src/simd.rs`,
            // `PLIRON_A64_CRYPTO`). Operands are cast to the op's lane shape
            // and the result back to the intrinsic's type.
            n if n.starts_with("pliron.va64.") => {
                use pliron_clif_opt::vecsel::bitcast_to;
                let (b8, w4, d2) = (clt::I8X16, clt::I32X4, clt::I64X2);
                fn cast(b: &mut FunctionBuilder, t: ClType, v: ir::Value) -> ir::Value {
                    if b.func.dfg.value_type(v) == t { v } else { bitcast_to(b, t, v) }
                }
                // A 64-bit vector widened to `i8x16` through `i64x2`.
                fn wide(b: &mut FunctionBuilder, v: ir::Value) -> ir::Value {
                    if b.func.dfg.value_type(v).bits() == 128 {
                        return cast(b, clt::I8X16, v);
                    }
                    let w = bitcast_to(b, clt::I64, v);
                    let w = b.ins().scalar_to_vector(clt::I64X2, w);
                    bitcast_to(b, clt::I8X16, w)
                }
                let r = match &n["pliron.va64.".len()..] {
                    // tbl: `out[i] = table[idx[i]]`, 0 past the table; tbx
                    // keeps the passthru lane there. A 64-bit operand is
                    // widened through `i64x2` (its upper lanes are dropped).
                    op if op.starts_with("tbl") || op.starts_with("tbx") => {
                        let nt: usize = op[3..].parse().unwrap();
                        let ext = op.starts_with("tbx");
                        let (pass, tabs) = if ext { (Some(a[0]), &a[1..1 + nt]) } else { (None, &a[..nt]) };
                        let idx = wide(&mut self.b, a[a.len() - 1]);
                        let tabs: Vec<_> = tabs.iter().map(|&t| wide(&mut self.b, t)).collect();
                        let mut r = self.b.ins().swizzle(tabs[0], idx);
                        for (k, &t) in tabs.iter().enumerate().skip(1) {
                            let off = self.b.ins().iconst(clt::I8, (16 * k) as i64);
                            let off = self.b.ins().splat(b8, off);
                            let ik = self.b.ins().isub(idx, off);
                            let s = self.b.ins().swizzle(t, ik);
                            r = self.b.ins().bor(r, s);
                        }
                        if let Some(p) = pass {
                            let p = wide(&mut self.b, p);
                            let lim = self.b.ins().iconst(clt::I8, (16 * nt) as i64);
                            let lim = self.b.ins().splat(b8, lim);
                            let m = self.b.ins().icmp(IntCC::UnsignedLessThan, idx, lim);
                            r = self.b.ins().bitselect(m, r, p);
                        }
                        if rt.bits() == 128 {
                            r
                        } else {
                            let w = bitcast_to(&mut self.b, d2, r);
                            let lo = self.b.ins().extractlane(w, 0);
                            return bitcast_to(&mut self.b, rt, lo);
                        }
                    }
                    "aese" => { let (x, y) = (cast(&mut self.b, b8, a[0]), cast(&mut self.b, b8, a[1])); self.b.ins().a64_aese(x, y) }
                    "aesd" => { let (x, y) = (cast(&mut self.b, b8, a[0]), cast(&mut self.b, b8, a[1])); self.b.ins().a64_aesd(x, y) }
                    "aesmc" => { let x = cast(&mut self.b, b8, a[0]); self.b.ins().a64_aesmc(x) }
                    "aesimc" => { let x = cast(&mut self.b, b8, a[0]); self.b.ins().a64_aesimc(x) }
                    "sha1h" => self.b.ins().a64_sha1h(a[0]),
                    op @ ("sha1c" | "sha1p" | "sha1m") => {
                        let (x, z) = (cast(&mut self.b, w4, a[0]), cast(&mut self.b, w4, a[2]));
                        match op {
                            "sha1c" => self.b.ins().a64_sha1c(x, a[1], z),
                            "sha1p" => self.b.ins().a64_sha1p(x, a[1], z),
                            _ => self.b.ins().a64_sha1m(x, a[1], z),
                        }
                    }
                    op @ ("sha1su0" | "sha256h" | "sha256h2" | "sha256su1") => {
                        let (x, y, z) = (cast(&mut self.b, w4, a[0]), cast(&mut self.b, w4, a[1]), cast(&mut self.b, w4, a[2]));
                        match op {
                            "sha1su0" => self.b.ins().a64_sha1su0(x, y, z),
                            "sha256h" => self.b.ins().a64_sha256h(x, y, z),
                            "sha256h2" => self.b.ins().a64_sha256h2(x, y, z),
                            _ => self.b.ins().a64_sha256su1(x, y, z),
                        }
                    }
                    op @ ("sha1su1" | "sha256su0") => {
                        let (x, y) = (cast(&mut self.b, w4, a[0]), cast(&mut self.b, w4, a[1]));
                        match op {
                            "sha1su1" => self.b.ins().a64_sha1su1(x, y),
                            _ => self.b.ins().a64_sha256su0(x, y),
                        }
                    }
                    op @ ("sha512h" | "sha512h2" | "sha512su1") => {
                        let (x, y, z) = (cast(&mut self.b, d2, a[0]), cast(&mut self.b, d2, a[1]), cast(&mut self.b, d2, a[2]));
                        match op {
                            "sha512h" => self.b.ins().a64_sha512h(x, y, z),
                            "sha512h2" => self.b.ins().a64_sha512h2(x, y, z),
                            _ => self.b.ins().a64_sha512su1(x, y, z),
                        }
                    }
                    "sha512su0" => { let (x, y) = (cast(&mut self.b, d2, a[0]), cast(&mut self.b, d2, a[1])); self.b.ins().a64_sha512su0(x, y) }
                    "pmull64" => {
                        let x = self.b.ins().scalar_to_vector(d2, a[0]);
                        let y = self.b.ins().scalar_to_vector(d2, a[1]);
                        self.b.ins().a64_pmull(x, y)
                    }
                    other => unreachable!("pliron.va64.{other}"),
                };
                if self.b.func.dfg.value_type(r) == rt { r } else { bitcast_to(&mut self.b, rt, r) }
            }
            "pliron.vfmin_x86" => {
                // Exact x86 minps/minpd semantics: returns y unless x < y.
                // Matches Cranelift lower.isle rule `bitselect(bitcast(fcmp(lt, x, y)), x, y)`.
                let c = self.b.ins().fcmp(FloatCC::LessThan, a[0], a[1]);
                let c = pliron_clif_opt::vecsel::bitcast_to(&mut self.b, rt, c);
                self.b.ins().bitselect(c, a[0], a[1])
            }
            "pliron.vfmax_x86" => {
                // Exact x86 maxps/maxpd semantics: returns y unless x > y (i.e. y < x).
                let c = self.b.ins().fcmp(FloatCC::LessThan, a[1], a[0]);
                let c = pliron_clif_opt::vecsel::bitcast_to(&mut self.b, rt, c);
                self.b.ins().bitselect(c, a[0], a[1])
            }
            "pliron.vcvtt_s32" => self.b.ins().x86_cvtt2dq(rt, a[0]),
            "pliron.vfcvt_from_sint" => self.b.ins().fcvt_from_sint(rt, a[0]),
            "pliron.vfcvt_from_uint" => self.b.ins().fcvt_from_uint(rt, a[0]),
            n if let Some(hex) = n.strip_prefix("pliron.vshuffle.") => {
                if hex.len() == 64 {
                    return self.vshuffle256(hex, a, rt);
                }
                let mut mask = [0u8; 16];
                for (i, slot) in mask.iter_mut().enumerate() {
                    *slot = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
                }
                let is_x64 = !self.wasm
                    && matches!(
                        self.m.isa().triple().architecture,
                        target_lexicon::Architecture::X86_64
                    );
                if !is_x64 || self.fn_has_ssse3 || sse2_native_shuffle(&mask) {
                    let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
                    let a8 = if self.b.func.dfg.value_type(a[0]) == clt::I8X16 {
                        a[0]
                    } else {
                        self.b.ins().bitcast(clt::I8X16, mf, a[0])
                    };
                    let b8 = if self.b.func.dfg.value_type(a[1]) == clt::I8X16 {
                        a[1]
                    } else {
                        self.b.ins().bitcast(clt::I8X16, mf, a[1])
                    };
                    let imm = self
                        .b
                        .func
                        .dfg
                        .immediates
                        .push(ir::ConstantData::from(&mask[..]));
                    let s = self.b.ins().shuffle(a8, b8, imm);
                    if rt == clt::I8X16 {
                        s
                    } else {
                        self.b.ins().bitcast(rt, mf, s)
                    }
                } else {
                    // Baseline x86-64 SSE2 without SSSE3: avoid Cranelift's
                    // `X86Pshufb` JIT libcall by lowering per-lane.
                    let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
                    let eb = rt.lane_type().bytes() as usize;
                    let lanes = rt.lane_count() as usize;
                    let lane_aligned = (0..lanes).all(|j| {
                        let base = mask[j * eb] as usize;
                        base.is_multiple_of(eb)
                            && (0..eb).all(|k| mask[j * eb + k] as usize == base + k)
                    });
                    if lane_aligned && self.b.func.dfg.value_type(a[0]) == rt && self.b.func.dfg.value_type(a[1]) == rt {
                        let c = self.b.func.dfg.constants.insert(vec![0u8; 16].into());
                        let mut v = self.b.ins().vconst(rt, c);
                        for j in 0..lanes {
                            let src_lane = mask[j * eb] as usize / eb;
                            let (src, l) = if src_lane < lanes {
                                (a[0], src_lane as u8)
                            } else {
                                (a[1], (src_lane - lanes) as u8)
                            };
                            let x = self.b.ins().extractlane(src, l);
                            v = self.b.ins().insertlane(v, x, j as u8);
                        }
                        v
                    } else {
                        let a8 = if self.b.func.dfg.value_type(a[0]) == clt::I8X16 {
                            a[0]
                        } else {
                            self.b.ins().bitcast(clt::I8X16, mf, a[0])
                        };
                        let b8 = if self.b.func.dfg.value_type(a[1]) == clt::I8X16 {
                            a[1]
                        } else {
                            self.b.ins().bitcast(clt::I8X16, mf, a[1])
                        };
                        let c = self.b.func.dfg.constants.insert(vec![0u8; 16].into());
                        let mut v = self.b.ins().vconst(clt::I8X16, c);
                        for (j, &m) in mask.iter().enumerate() {
                            let (src, l) = if m < 16 { (a8, m) } else { (b8, m - 16) };
                            let x = self.b.ins().extractlane(src, l);
                            v = self.b.ins().insertlane(v, x, j as u8);
                        }
                        if rt == clt::I8X16 {
                            v
                        } else {
                            self.b.ins().bitcast(rt, mf, v)
                        }
                    }
                }
            }
            "pliron.vsnarrow" => self.b.ins().snarrow(a[0], a[1]),
            "pliron.vunarrow" => self.b.ins().unarrow(a[0], a[1]),
            "pliron.vpmaddwd" => self.b.ins().sdot(a[0], a[1]),
            // Cranelift's `x86_pmaddubsw(x, y)` lowers to `(x64_pmaddubsw y x)`
            // (taking signed bytes first, unsigned bytes second), opposite to
            // Intel/LLVM `pmadd.ub.sw(unsigned, signed)` — swap operands here.
            "pliron.vpmaddubsw" => self.b.ins().x86_pmaddubsw(a[1], a[0]),
            "pliron.vpsadbw" => self.b.ins().x86_psadbw(a[0], a[1]),
            "pliron.vsadd_sat" => self.b.ins().sadd_sat(a[0], a[1]),
            "pliron.vuadd_sat" => self.b.ins().uadd_sat(a[0], a[1]),
            "pliron.vssub_sat" => self.b.ins().ssub_sat(a[0], a[1]),
            "pliron.vusub_sat" => self.b.ins().usub_sat(a[0], a[1]),
            "pliron.vsmin" => self.b.ins().smin(a[0], a[1]),
            "pliron.vsmax" => self.b.ins().smax(a[0], a[1]),
            "pliron.vumin" => self.b.ins().umin(a[0], a[1]),
            "pliron.vumax" => self.b.ins().umax(a[0], a[1]),
            // Truncate each lane to half width: mask to the low half (so
            // the saturating `unarrow` is exact), narrow into a 128-bit
            // vector, keep its low 64 bits (`rt` is a 64-bit vector).
            "pliron.vtrunc" => {
                let st = self.b.func.dfg.value_type(a[0]);
                let lane = st.lane_type();
                // aarch64: the low half of every lane is one `uzp1` of the
                // vector with itself (`vshrn_n_u16`'s narrow in memchr's
                // match mask was `movi; and; sqxtun`).
                // Opt-in (`PLIRON_VTRUNC_UZP=1`): on by default it fails
                // the `simdshift` stanza ("movemask not vectorized"; a
                // later match expects the mask-and-narrow form).
                if st.bits() == 128
                    && matches!(
                        self.m.isa().triple().architecture,
                        target_lexicon::Architecture::Aarch64(_)
                    )
                    && pliron_cfg::env_is("PLIRON_VTRUNC_UZP", "1")
                {
                    let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
                    let half = (lane.bits() / 16) as usize;
                    let b8 = if st == clt::I8X16 { a[0] } else { self.b.ins().bitcast(clt::I8X16, mf, a[0]) };
                    let mask: Vec<u8> =
                        (0..16 / half).flat_map(|j| (0..half).map(move |k| (2 * j * half + k) as u8)).collect();
                    let m = self.b.func.dfg.immediates.push(ir::ConstantData::from(&mask[..]));
                    let n = self.b.ins().shuffle(b8, b8, m);
                    let q = self.b.ins().bitcast(clt::I64X2, mf, n);
                    let lo = self.b.ins().extractlane(q, 0);
                    return self.b.ins().bitcast(rt, mf, lo);
                }
                let mask = (1u64 << (lane.bits() / 2)) - 1;
                let k = self.b.ins().iconst(lane, mask as i64);
                let m = self.b.ins().splat(st, k);
                let x = self.b.ins().band(a[0], m);
                let n = self.b.ins().unarrow(x, x);
                let q = self.b.ins().bitcast(clt::I64X2, MemFlagsData::new().with_endianness(ir::Endianness::Little), n);
                let lo = self.b.ins().extractlane(q, 0);
                self.b.ins().bitcast(rt, MemFlagsData::new().with_endianness(ir::Endianness::Little), lo)
            }
            n => unreachable!("{n}"),
        }
    }

    /// IEEE `minNum`/`maxNum` (`quiet_snan = false`: `llvm.minnum`/`llvm.maxnum`)
    /// or `minimumNumber`/`maximumNumber` (`quiet_snan = true`: `llvm.minimumnum`/
    /// `llvm.maximumnum`, Rust `f32::min`/`max`) on a scalar or a native vector
    /// leaf, using the zero-tie and NaN-payload shape stock LLVM emits for this
    /// target.
    fn fminmax_num(&mut self, max: bool, quiet_snan: bool, a: ir::Value, b: ir::Value) -> ir::Value {
        use pliron_clif_opt::vecsel::MinmaxSemantics;
        let sem = if self.st.target.is_wasm() {
            MinmaxSemantics::WasmTieSecond
        } else if self.st.target.is_x64() {
            MinmaxSemantics::X86TieSecond
        } else if self.st.target.is_aarch64() && crate::env_is("PLIRON_A64_FMINMAXNM", "1") {
            if quiet_snan {
                MinmaxSemantics::Aarch64Nm
            } else {
                MinmaxSemantics::Aarch64MaxNum
            }
        } else {
            MinmaxSemantics::CanonicalZero
        };
        pliron_clif_opt::vecsel::fminmax_num(&mut self.b, max, a, b, sem)
    }

    fn spill_vec_cap16(&self, al: u64) -> bool {
        al > 16
            && ((self.st.target.is_aarch64() && pliron_cfg::env_is("PLIRON_ALIGN16_LOCAL_A64", "1"))
                || (self.st.target.is_x64()
                    && pliron_cfg::env_is("PLIRON_ALIGN16_SPILLVEC_X64", "1")))
    }

    fn spill_vec(&mut self, v: Value, a: &Vals) -> (ir::Value, u64, MemFlagsData) {
        let (sz, al) = size_align(self.ctx, v.get_type(self.ctx));
        // `spill_vec` only creates an internal, non-escaping scratch slot for
        // dynamic `extractelement`/`insertelement`/shuffle. Over-aligned
        // (`>16 B`) slots emit `band(iadd(stack_addr, align-1), -align)` in
        // `slot`, which hides the slot from `slotprom`, `loadfwd`, and `dse`
        // even after `unroll` turns every index into a constant (CubeCL
        // tile-DSL `f16`/`bf16` microkernel: 64+ dead stores, 40 vs 8 fcvtl,
        // 116-119 vs 29 spills, 880B vs 144B frame).
        let cap16 = self.spill_vec_cap16(al);
        let al = if cap16 { 16 } else { al };
        let p = self.slot(sz, al);
        let es = match classify(self.ctx, v.get_type(self.ctx)) {
            TyK::Vector(e, _) => size_align(self.ctx, e).0,
            _ => sz / a.len() as u64,
        };
        let mf = if cap16 {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::trusted()
        };
        for (x, &(o, _)) in a.iter().zip(self.ty_leaves(v.get_type(self.ctx)).iter()) {
            self.b.ins().store(mf, *x, p, o as i32);
        }
        (p, es, mf)
    }

    fn dyn_index(&mut self, base: ir::Value, idx: Value, scale: u64, nuw: bool) -> ir::Value {
        let x = self.get1(idx);
        // Index arithmetic happens at pointer width: `base + idx*scale`
        // needs both operands at the pointer type.
        let x = self.resize(x, self.tcfg.pointer_type(), true);
        let off = self.b.ins().imul_imm_s(x, scale as i64);
        let addr = self.b.ins().iadd(base, off);
        // `gep nuw` (`ptr.add`, slice indexing): LangRef makes each
        // `idx*size` product and the offset add `nuw` too. Record the
        // fact (`vfacts.nw`) so `(x*size)>>log2(size)` round-trips —
        // `end.sub_ptr(start)` inside `slice::Iter::len` — can fold
        // back to `x`, and `ranges` can tighten `imul` bounds.
        if nuw {
            use pliron_clif_opt::vfacts::{NUW, Nw};
            for v in [off, addr] {
                if *VFACTS_NW
                    && let cranelift_codegen::ir::ValueDef::Result(i, 0) =
                        self.b.func.dfg.value_def(v)
                    && let cranelift_codegen::ir::InstructionData::Binary { opcode, args } =
                        self.b.func.dfg.insts[i]
                    && matches!(
                        opcode,
                        cranelift_codegen::ir::Opcode::Iadd | cranelift_codegen::ir::Opcode::Imul
                    )
                    && !self.vfacts.nw.contains_key(&v)
                {
                    self.vfacts.nw.insert(v, Nw { bits: NUW, op: opcode, args });
                }
            }
            if *LOOPIDIOM_NUW
                && let cranelift_codegen::ir::ValueDef::Result(i, 0) =
                    self.b.func.dfg.value_def(addr)
                && let cranelift_codegen::ir::InstructionData::Binary {
                    opcode: cranelift_codegen::ir::Opcode::Iadd,
                    args,
                } = self.b.func.dfg.insts[i]
                && !self.vfacts.gep_nuw.contains_key(&addr)
            {
                self.vfacts.gep_nuw.insert(
                    addr,
                    pliron_clif_opt::vfacts::GepNuw {
                        args,
                        const_off: None,
                        scaled_off: Some((x, scale)),
                    },
                );
            }
        }
        addr
    }

    fn fcvt_sat(&mut self, signed: bool, t: ClType, x: ir::Value) -> ir::Value {
        let ft = self.b.func.dfg.value_type(x);
        if ft == clt::F16 {
            // compiler-builtins doesn't ship `__fix*hf*`; f16->f32 is exact,
            // so extending first preserves the saturating result.
            let x = self.h2f(x);
            return self.fcvt_sat(signed, t, x);
        }
        if t == clt::I128 || ft == clt::F128 {
            // Cranelift can't convert floats to i128 nor anything to/from
            // f128; compiler-builtins' helpers saturate.
            let sfx = match ft {
                clt::F32 => "sf",
                clt::F64 => "df",
                _ => "tf",
            };
            let (isx, it) = if t == clt::I128 {
                ("ti", clt::I128)
            } else if t.bits() > 32 {
                ("di", clt::I64)
            } else {
                ("si", clt::I32)
            };
            let name = format!("__fix{}{}{}", if signed { "" } else { "uns" }, sfx, isx);
            let r = self.libcall(&name, &[ft], &[it], &[x])[0];
            if it == t {
                return r;
            }
            // Saturate to the narrow range before reducing.
            let (lo, hi) = if signed {
                (-(1i64 << (t.bits() - 1)), (1i64 << (t.bits() - 1)) - 1)
            } else {
                (0, (1i64 << t.bits()) - 1)
            };
            let lo = self.b.ins().iconst(clt::I32, lo);
            let hi = self.b.ins().iconst(clt::I32, hi);
            let r = if signed {
                self.b.ins().smax(r, lo)
            } else {
                self.b.ins().umax(r, lo)
            };
            let r = if signed {
                self.b.ins().smin(r, hi)
            } else {
                self.b.ins().umin(r, hi)
            };
            return self.b.ins().ireduce(t, r);
        }
        let it = if t.bits() < 32 { clt::I32 } else { t };
        let r = if signed {
            self.b.ins().fcvt_to_sint_sat(it, x)
        } else {
            self.b.ins().fcvt_to_uint_sat(it, x)
        };
        if it == t {
            return r;
        }
        // Saturate to the narrow range before reducing.
        let (lo, hi) = if signed {
            (-(1i64 << (t.bits() - 1)), (1i64 << (t.bits() - 1)) - 1)
        } else {
            (0, (1i64 << t.bits()) - 1)
        };
        let lo = self.b.ins().iconst(clt::I32, lo);
        let hi = self.b.ins().iconst(clt::I32, hi);
        let r = if signed {
            self.b.ins().smax(r, lo)
        } else {
            self.b.ins().umax(r, lo)
        };
        let r = if signed {
            self.b.ins().smin(r, hi)
        } else {
            self.b.ins().umin(r, hi)
        };
        self.b.ins().ireduce(t, r)
    }

    fn lower_gep(&mut self, op: Ptr<Operation>, base: Value) {
        let ctx = self.ctx;
        let gep = Operation::get_op::<GetElementPtrOp>(op, ctx).unwrap();
        let idxs = gep.indices(ctx);
        let gep_nuw = gep.no_wrap_flags(ctx).contains(GepNoWrapFlags::NUW);
        let mut cur = gep.src_elem_type(ctx);
        let mut addr = self.get1(base);
        let base_v = addr;
        for (k, idx) in idxs.iter().enumerate() {
            let c = match idx {
                GepIndex::Constant(c) => Some(*c as i128),
                GepIndex::Value(v) => self.const_int(*v),
            };
            let scale;
            if k == 0 {
                scale = size_align(ctx, cur).0;
            } else {
                match classify(ctx, cur) {
                    TyK::Struct(fs, packed) => {
                        let i = c.expect("struct GEP index must be constant") as usize;
                        let offs = struct_offsets(ctx, &fs, packed).0;
                        addr = self.b.ins().iadd_imm_s(addr, offs[i] as i64);
                        cur = fs[i];
                        continue;
                    }
                    TyK::Array(e, _) | TyK::Vector(e, _) => {
                        cur = e;
                        scale = size_align(ctx, e).0;
                    }
                    k => panic!("GEP into {k:?}"),
                }
            }
            match (c, idx) {
                (Some(c), _) => {
                    if c != 0 {
                        addr = self
                            .b
                            .ins()
                            .iadd_imm_s(addr, (c as i64).wrapping_mul(scale as i64));
                        if *LOOPIDIOM_NUW
                            && gep_nuw
                            && c > 0
                            && c.checked_mul(scale as i128)
                                .is_some_and(|o| o > 0 && o <= i64::MAX as i128)
                            && let cranelift_codegen::ir::ValueDef::Result(i, 0) =
                                self.b.func.dfg.value_def(addr)
                            && let cranelift_codegen::ir::InstructionData::Binary {
                                opcode: cranelift_codegen::ir::Opcode::Iadd,
                                args,
                            } = self.b.func.dfg.insts[i]
                            && !self.vfacts.gep_nuw.contains_key(&addr)
                        {
                            self.vfacts.gep_nuw.insert(
                                addr,
                                pliron_clif_opt::vfacts::GepNuw {
                                    args,
                                    const_off: Some((c as i64).wrapping_mul(scale as i64) as u64),
                                    scaled_off: None,
                                },
                            );
                        }
                    }
                }
                (None, GepIndex::Value(v)) => addr = self.dyn_index(addr, *v, scale, gep_nuw),
                _ => unreachable!(),
            }
        }
        // `getelementptr inbounds` from rustc (`ptr.add` cursor bumps,
        // `slice::Iter` advances) carries the no-wrap flag on the op itself;
        // `st.inbounds` covers our own `inbounds_gep` emissions. Either one
        // keeps the derived base non-null so jumpthread's null-guard folds
        // can collapse the `Option<NonNull>` safe-load selects iterators
        // emit. The rustc-flag path is off by default: folding the extra
        // guards reshapes the `split_whitespace` dispatch badly enough to
        // cost ~8% on tokenize while the chars loop it was aimed at gains
        // nothing (see `chars_alpha` in docs/history/coordination-ledger.md).
        static IBNN: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| crate::env_is("PLIRON_INBOUNDSNN", "1"));
        if addr != base_v
            && (self.st.inbounds.contains(op)
                || (*IBNN && gep.no_wrap_flags(ctx).contains(GepNoWrapFlags::INBOUNDS)))
        {
            self.derived.insert(addr, base_v);
        }
        self.set1(op, addr);
    }

    /// An `invoke`: `try_call` whose exception edge stores the exception
    /// pointer in `self.exn` and jumps to the landing block.
    // r[impl native.eh.try-call]
    // r[impl clif.lower.invoke]
    fn try_call(
        &mut self,
        target: Result<FuncRef, (ir::Value, ir::SigRef)>,
        args: &[ir::Value],
        catch: Ptr<BasicBlock>,
        is_catch: bool,
    ) -> (ir::Inst, Vals) {
        if self.eh_data.is_some() && !self.seh() {
            // Emulated EH: call normally, then branch to the funclet block
            // when `__pliron_eh.flag` is set (the pad reads `pliron.eh.exn`).
            let inst = match target {
                Ok(fref) => self.b.ins().call(fref, args),
                Err((addr, sigref)) => self.b.ins().call_indirect(sigref, addr, args),
            };
            let rs: Vals = self.b.inst_results(inst).iter().copied().collect();
            self.eh_check(Some(catch));
            return (inst, rs);
        }
        use cranelift_codegen::ir::{
            BlockArg, ExceptionTableData, ExceptionTableItem, ExceptionTag,
        };
        let sr = match target {
            Ok(fr) => self.b.func.dfg.ext_funcs[fr].signature,
            Err((_, sr)) => sr,
        };
        let rets: Vec<ClType> = self.b.func.dfg.signatures[sr]
            .returns
            .iter()
            .map(|r| r.value_type)
            .collect();
        let normal = self.b.create_block();
        let nargs: Vec<BlockArg> = (0..rets.len())
            .map(|i| BlockArg::TryCallRet(i as u32))
            .collect();
        let ncall = self.b.func.dfg.block_call(normal, &nargs);
        let pre = self.b.create_block();
        let pt = self.tcfg.pointer_type();
        let callee_cc = self.b.func.dfg.signatures[sr].call_conv;
        // Windows fastcall has no payload registers: the SEH personality
        // stashes the exception in `__pliron_eh` instead.
        let payload = !callee_cc.exception_payload_types(pt).is_empty();
        let pargs: &[BlockArg] = if payload { &[BlockArg::TryCallExn(0)] } else { &[] };
        let pcall = self.b.func.dfg.block_call(pre, pargs);
        let tag = if is_catch {
            crate::eh::EXCEPTION_HANDLER_CATCH
        } else {
            crate::eh::EXCEPTION_HANDLER_CLEANUP
        };
        let et = self
            .b
            .func
            .dfg
            .exception_tables
            .push(ExceptionTableData::new(
                sr,
                ncall,
                [ExceptionTableItem::Tag(
                    ExceptionTag::with_number(tag).unwrap(),
                    pcall,
                )],
            ));
        let inst = match target {
            Ok(fr) => self.b.ins().try_call(fr, args, et),
            Err((addr, _)) => self.b.ins().try_call_indirect(addr, args, et),
        };
        self.b.switch_to_block(pre);
        self.b.set_cold_block(pre);
        let p = if payload {
            self.b.append_block_param(pre, pt)
        } else {
            let tls = self.eh_tls();
            self.b.ins().load(pt, MemFlagsData::new(), tls, 8)
        };
        self.b.def_var(self.exn.unwrap(), p);
        let lp = self.blocks[&catch];
        self.b.ins().jump(lp, &[]);
        self.b.switch_to_block(normal);
        self.cconst.clear();
        let rs = rets
            .into_iter()
            .map(|t| self.b.append_block_param(normal, t))
            .collect();
        (inst, rs)
    }

    // r[impl native.win.throw]
    fn lower_call(&mut self, op: Ptr<Operation>) {
        let ctx = self.ctx;
        let call = Operation::get_op::<CallOp>(op, ctx).unwrap();
        let info = &self.st.calls[op];
        let fn_ty = info.fn_ty;
        let cc = match call.callee(ctx) {
            CallOpCallable::Direct(id) => {
                let sym = &self.st.ident_to_sym[&id.to_string()];
                if self.internal.contains(sym)
                    || self
                        .st
                        .funcs
                        .get(sym)
                        .is_some_and(|f| is_tail_fn(self.m.isa().triple(), f))
                {
                    CallConv::Tail
                } else {
                    self.cc
                }
            }
            _ => self.cc,
        };
        // The caller recorded an explicit ABI override (e.g. `extern "win64"`
        // called on a SysV host).
        let cc = info.cc.unwrap_or(cc);
        let mut sig = make_sig(ctx, fn_ty, &info.exts, cc);
        if pliron_cfg::tracing_on() {
            tracing::debug!(
                target: "pliron::lower",
                callee = ?match call.callee(ctx) {
                    CallOpCallable::Direct(id) => self.st.ident_to_sym.get(&id.to_string()).cloned(),
                    CallOpCallable::Indirect(_) => None,
                },
                callsig = ?format!("{} params -> {} rets", sig.params.len(), sig.returns.len()),
            );
        }
        let args: Vec<Value> = call.args(ctx);
        let mut cargs = Vec::new();
        // Which pliron operand each CLIF arg expands from (for `nocap`
        // lookup); usize::MAX marks entries with no source operand
        // (variadic buffer pointer, trampoline padding).
        let mut csrc = Vec::new();
        for (ai, a) in args.iter().enumerate() {
            let vs = self.get(*a);
            csrc.extend(std::iter::repeat_n(ai, vs.len()));
            cargs.extend(vs);
        }
        // `black_box` barriers arrive as calls to never-defined
        // `__pliron_bb*`/`__pliron_bbm` symbols (flagged in CallInfo by
        // `call_bb`); emit the zero-instruction CLIF `black_box` op
        // instead of a real call. One op per leaf covers scalars, pairs
        // and multi-leaf vectors; `__pliron_bbm`'s pointer arg carries
        // the `~{memory}` clobber. Fall back on the callee name: a pass
        // that recreates the CallOp loses the `bb` flag.
        let bb = info.bb
            || match call.callee(ctx) {
                CallOpCallable::Direct(id) => self
                    .st
                    .ident_to_sym
                    .get(&id.to_string())
                    .is_some_and(|s| s.starts_with("__pliron_bb")),
                _ => false,
            };
        // r[impl clif.lower.blackbox]
        if bb {
            // A non-null fact on the IR-level barrier result is a fact
            // about the value the barrier returns (`bb_val` seeds it from
            // the operand leaf's reference layout under PLIRON_BBNN).
            // `set` does not do `set1`'s fact transfer, and waiting for
            // jumpthread to look through the CLIF op is too late: the
            // fact exists only on this result. Carry it onto the CLIF
            // black_box result here.
            let nn = self.st.nonnull.contains(op);
            let mut rs = Vals::new();
            for &a in &cargs {
                let r = self.b.ins().black_box(a);
                if nn {
                    self.nonnull.insert(r);
                }
                rs.push(r);
            }
            if op.deref(ctx).get_num_results() > 0 {
                self.set(op, rs);
            }
            return;
        }
        // Short constant-length memcmp/bcmp: inline word compares instead of
        // libc. Rust slice equality emits these through `core::intrinsics::
        // compare_bytes`; keyword and short-literal checks otherwise pay a
        // symbol call (and its register-save traffic) for a handful of bytes.
        if let CallOpCallable::Direct(id) = call.callee(ctx)
            && let Some(sym) = self.st.ident_to_sym.get(&id.to_string())
            && matches!(sym.as_str(), "memcmp" | "bcmp")
            && args.len() == 3
            && cargs.len() == 3
            && let Some(n) = self.const_int(args[2])
            && self.inline_memcmp_const(op, cargs[0], cargs[1], n, sym == "bcmp")
        {
            return;
        }
        // NEON pairwise ops arrive as calls to one-instruction asm stubs
        // (`asm.rs` `llvm_intrinsic_stub`); see `neon_pairwise`.
        if let CallOpCallable::Direct(id) = call.callee(ctx)
            && let Some(r) = self
                .st
                .ident_to_sym
                .get(&id.to_string())
                .filter(|s| s.starts_with("__pliron_llvm_aarch64_neon_"))
                .cloned()
                .and_then(|s| self.neon_pairwise(&s, &cargs))
        {
            self.set1(op, r);
            return;
        }
        // `PLIRON_A64_ISB`: `core::hint::spin_loop` on aarch64 is one `isb
        // sy` instead of a call to its stub (the call made the function a
        // non-leaf: tokio's `list::Rx::pop` saved ten registers on every
        // call for a spin it rarely takes). The barrier argument is always
        // SY (15) from Rust; the stub ignored it too.
        if *A64_ISB
            && let CallOpCallable::Direct(id) = call.callee(ctx)
            && self.st.ident_to_sym.get(&id.to_string()).is_some_and(|s| s == "__pliron_llvm_aarch64_isb")
        {
            self.b.ins().a64_isb();
            return;
        }
        // C variadic: fn_ty only has the fixed params. Foreign callees get the
        // real SysV ABI (extra args passed like ordinary arguments); callees
        // compiled by this backend get the args packed in a buffer whose
        // address is the extra param make_sig appends.
        let var_arg = matches!(classify(ctx, fn_ty), TyK::Func(_, _, true));
        if var_arg {
            // Indirect calls could target foreign variadic callees, so they
            // always use the real SysV convention (fn pointers to our own
            // variadic defs aren't distinguishable and would need a shim).
            // Direct calls whose sym is a foreign variadic get the real
            // convention too: sym_addr redirects them to the %al trampoline.
            // Wasm has no foreign ABIs: every callee is linked into the same
            // module and its variadic def expects the packed-buffer param.
            let foreign = !self.wasm
                && (info.foreign
                    || match call.callee(ctx) {
                        CallOpCallable::Indirect(_) => true,
                        CallOpCallable::Direct(ident) => {
                            let sym = &self.st.ident_to_sym[&ident.to_string()];
                            self.st.funcs.get(sym).is_some_and(|f| {
                                !has_body(self.ctx, f.op)
                                    && matches!(classify(self.ctx, f.ty), TyK::Func(_, _, true))
                            })
                        }
                    });
            if foreign {
                sig.params.pop();
                let fixed = sig.params.len();
                for i in fixed..cargs.len() {
                    // Darwin variadic stack slots are 8 bytes minimum; a
                    // narrower param would pack at its natural size and
                    // misalign every later va_arg. Promote like C does:
                    // sub-64-bit ints zero-extend (the callee reads the
                    // low bits anyway) and f32 promotes to f64.
                    let v = cargs[i];
                    let t = self.b.func.dfg.value_type(v);
                    let (v, t) = if t.is_int() && t.bits() < 64 {
                        (self.b.ins().uextend(clt::I64, v), clt::I64)
                    } else if t == clt::F32 {
                        (self.b.ins().fpromote(clt::F64, v), clt::F64)
                    } else {
                        (v, t)
                    };
                    cargs[i] = v;
                    sig.params.push(AbiParam::new(t));
                }
                if cc == CallConv::AppleAarch64 && sig.params.len() > fixed {
                    // Darwin puts every variadic argument on the stack, but
                    // Cranelift does not distinguish variadic params: pad the
                    // argument list with dummies so the real variadic
                    // arguments land past x7/v7. AAPCS64 allocates the
                    // integer and FP banks independently, so both are
                    // filled; variadic scalars beyond that are unsupported
                    // (e.g. vector or f128 varargs).
                    assert!(
                        sig.params[fixed..].iter().all(|p| p.value_type.is_int()
                            || matches!(p.value_type, clt::F32 | clt::F64)),
                        "unsupported argument type in C-variadic call on aarch64-apple-darwin"
                    );
                    let sret = usize::from(matches!(
                        sig.params[0].purpose,
                        ArgumentPurpose::StructReturn
                    ));
                    let (mut xi, mut vi) = (0usize, 0usize);
                    for p in &sig.params[sret..fixed] {
                        if p.value_type.is_int() {
                            xi += if p.value_type.bits() == 128 { 2 } else { 1 };
                        } else {
                            vi += 1;
                        }
                    }
                    for _ in xi..8 {
                        sig.params.insert(fixed, AbiParam::new(clt::I64));
                        cargs.insert(fixed, self.b.ins().iconst(clt::I64, 0));
                        csrc.insert(fixed, usize::MAX);
                    }
                    for _ in vi..8 {
                        sig.params.insert(fixed, AbiParam::new(clt::F64));
                        cargs.insert(fixed, self.b.ins().f64const(Ieee64::with_bits(0)));
                        csrc.insert(fixed, usize::MAX);
                    }
                }
            } else {
                // SysV overflow-area layout: each vararg in an 8-byte slot
                // aligned to its alignment (capped at 16), leaves at their
                // struct offsets. A VaList forwarding this buffer to a foreign
                // callee then decodes it identically to a real register-save
                // area's overflow region. On wasm the buffer IS the real ABI
                // (BasicCABI): 4-byte slots at natural alignment, and
                // aggregates other than single-element structs are indirect
                // (the slot holds a pointer to a copy).
                let fixed = sig.params.len() - 1;
                let mut seen = 0usize;
                let mut first = args.len();
                for (i, &a) in args.iter().enumerate() {
                    if seen >= fixed {
                        first = i;
                        break;
                    }
                    seen += self.get(a).len();
                }
                cargs.drain(fixed..);
                csrc.drain(fixed..);
                let mut off = 0u64;
                let mut plan = Vec::new();
                for &a in &args[first..] {
                    let ty = a.get_type(ctx);
                    let ind = self.wasm && va_indirect(ctx, ty);
                    let (size, align) = if ind { (4, 4) } else { size_align(ctx, ty) };
                    off = if self.wasm {
                        align_to(off, align)
                    } else {
                        off.next_multiple_of(align.clamp(8, 16))
                    };
                    let slot = off;
                    off += if self.wasm {
                        align_to(size, 4)
                    } else {
                        size.max(8).next_multiple_of(8)
                    };
                    plan.push((a, ty, ind, slot));
                }
                let buf = self.slot(off.max(1), 16);
                for (a, ty, ind, slot) in plan {
                    if ind {
                        let (sz, al) = size_align(ctx, ty);
                        let dst = self.slot(sz.max(1), al.max(1));
                        let lv = self.st.leaves(ctx, ty);
                        for ((lo, _), v) in lv.iter().copied().zip(self.get(a)) {
                            self.b.ins().store(MemFlagsData::new(), v, dst, lo as i32);
                        }
                        self.b
                            .ins()
                            .store(MemFlagsData::new(), dst, buf, slot as i32);
                    } else {
                        let lv = self.st.leaves(ctx, ty);
                        for ((lo, _), v) in lv.iter().copied().zip(self.get(a)) {
                            self.b
                                .ins()
                                .store(MemFlagsData::new(), v, buf, (slot + lo) as i32);
                        }
                    }
                }
                cargs.push(buf);
                csrc.push(usize::MAX);
            }
        }
        // Emulated EH: a post-call flag check is only needed when the callee
        // might "throw". Leaf asm stubs/wrappers can never throw; vararg
        // trampolines tail-jump to the callee and can.
        let mut maythrow = true;
        let mut callee_sym = None;
        let target = match call.callee(ctx) {
            CallOpCallable::Direct(ident) => {
                let sym = &self.st.ident_to_sym[&ident.to_string()].clone();
                callee_sym = Some(sym.clone());
                maythrow = !self.st.funcs.get(sym).is_some_and(|f| f.nounwind)
                    // An emulated raise is a store to the `__pliron_eh` TLS
                    // slot; a strict-nowrite callee can contain none.
                    && self.st.nowrite.get(sym).copied() != Some(true)
                    && !(sym.starts_with("__pliron_asm_")
                        || sym.starts_with("__pliron_llvm_")
                        || sym.starts_with("__pliron_a64_"));
                match self.ids.get(sym).copied() {
                    Some(Sym::F(fid, declty)) if declty == fn_ty && !var_arg => {
                        let nw = self.st.nowrite.get(sym).copied();
                        let fr = self.call_fref(fid);
                        if !maythrow {
                            self.nounwind.insert(fr);
                        }
                        // On emulated EH (wasm, or COFF with `PLIRON_SEH=0`),
                        // `invoke` and may-throw calls lower to plain `Call`s
                        // that return normally with `__pliron_eh.flag = 1`
                        // and unwind-path writes. `nowrite = Some(false)`
                        // ("write-free only on normal return") would let
                        // `loadfwd` forward the stale flag across the call
                        // (e.g. `tests/wasm/unwind` `resume_unwind` trap).
                        let emulated_eh = self.eh_data.is_some() && !self.seh();
                        if let Some(strict) = nw
                            && (strict || !emulated_eh || !maythrow)
                        {
                            self.nowrite.insert(fr, strict);
                        }
                        if let Some(f) = self.st.funcs.get(sym) {
                            let m = f
                                .frozen
                                .iter()
                                .fold(0u64, |m, &(i, _)| if i < 64 { m | 1 << i } else { m });
                            if m != 0 {
                                self.call_frozen.insert(fr, m);
                            }
                        }
                        Ok(fr)
                    }
                    _ => {
                        let addr = self.sym_addr(&sym.clone());
                        Err((addr, self.b.import_signature(sig)))
                    }
                }
            }
            CallOpCallable::Indirect(v) => {
                let addr = self.get1(v);
                if var_arg && self.sysv_x64() {
                    // fp appended as a hidden last argument; a per-register
                    // stub sets %al=8 then tail-jumps to it (fp's SysV
                    // register is computed positionally).
                    cargs.push(addr);
                    csrc.push(usize::MAX);
                    sig.params.push(AbiParam::new(self.tcfg.pointer_type()));
                    const INT_REGS: [&str; 6] = ["rdi", "rsi", "rdx", "rcx", "r8", "r9"];
                    let n_int = sig.params[..sig.params.len() - 1]
                        .iter()
                        .filter(|p| {
                            p.value_type.is_int()
                                && p.purpose == cranelift_codegen::ir::ArgumentPurpose::Normal
                        })
                        .count();
                    match INT_REGS.get(n_int) {
                        Some(reg) => {
                            let t = format!("__pliron_va8_ind_{reg}");
                            if !self.va_fids.contains_key(&t) {
                                let id =
                                    self.m.declare_function(&t, Linkage::Import, &sig).unwrap();
                                self.va_fids.insert(t.clone(), id);
                            }
                            let macho = self.m.isa().triple().binary_format
                                == target_lexicon::BinaryFormat::Macho;
                            va_tramps_insert(va_tramp_ind_asm(reg, macho));
                            Ok(self.call_fref(self.va_fids[&t]))
                        }
                        // fp lands on the stack (rare): call it directly; %al
                        // stays wrong for float varargs there.
                        None => Err((addr, self.b.import_signature(sig))),
                    }
                } else {
                    Err((addr, self.b.import_signature(sig)))
                }
            }
        };
        if self.eh_data.is_some()
            && let CallOpCallable::Direct(ident) = call.callee(ctx)
        {
            // Emulated EH: a "throw" records the exception in `__pliron_eh`
            // and unwinds by early-return instead of raising SEH.
            let sym = self.st.ident_to_sym[&ident.to_string()].as_str();
            if self.wasm {
                // The wasm emulated-EH intrinsics: __pliron_eh is the
                // {flag@0, exn@4} word the linker synthesizes (FL::call).
                let tls = self.eh_tls();
                let mf = MemFlagsData::new();
                // r[impl wasm.eh.intrinsics]
                if sym == "llvm.wasm.throw" || sym == "__pliron_llvm_wasm_throw" {
                    self.b.ins().store(mf, cargs[1], tls, 4);
                    self.eh_raise();
                    return;
                }
                if sym == "llvm.wasm.rethrow" || sym == "__pliron_llvm_wasm_rethrow" {
                    self.eh_raise();
                    return;
                }
                if sym == "llvm.wasm.get_exception" || sym == "__pliron_llvm_wasm_get_exception" {
                    let v = self.b.ins().load(self.tcfg.pointer_type(), mf, tls, 4);
                    self.set(op, smallvec![v]);
                    return;
                }
                if sym == "llvm.wasm.get_ehselector"
                    || sym == "llvm.wasm.landingpad_index"
                    || sym == "__pliron_llvm_wasm_get_ehselector"
                    || sym == "__pliron_llvm_wasm_landingpad_index"
                {
                    let z = self.b.ins().iconst(clt::I32, 0);
                    self.set(op, smallvec![z]);
                    return;
                }
            }
            if !self.wasm && sym == "_CxxThrowException" && !self.seh() {
                // `panic_unwind::seh::Exception` = { canary, payload } = 24
                // bytes; copy it into the TLS buffer so it outlives the
                // unwound frame.
                let tls = self.eh_tls();
                let mf = MemFlagsData::new();
                let vs: Vec<ir::Value> = (0..3)
                    .map(|i| {
                        self.b
                            .ins()
                            .load(self.tcfg.pointer_type(), mf, cargs[0], i * 8)
                    })
                    .collect();
                for (i, v) in vs.into_iter().enumerate() {
                    self.b.ins().store(mf, v, tls, 16 + i as i32 * 8);
                }
                let bufp = self.b.ins().iadd_imm_s(tls, 16);
                self.b.ins().store(mf, bufp, tls, 8);
                self.eh_raise();
                return;
            }
            if self.seh() && sym == "_Unwind_Resume" {
                self.seh_rethrow(cargs[0]);
                return;
            }
            if !self.wasm && sym == "_Unwind_Resume" {
                let tls = self.eh_tls();
                self.b.ins().store(MemFlagsData::new(), cargs[0], tls, 8);
                self.eh_raise();
                return;
            }
        }
        if info.tail && self.own_tail {
            // `return_call` produces no results, but the dead Return op after
            // it still reads the call's result operand — bind dummies.
            let mut dummies = Vals::new();
            for p in self.b.func.signature.returns.clone() {
                dummies.push(self.iconst_any(p.value_type, 0));
            }
            if !dummies.is_empty() {
                self.set(op, dummies);
            }
            match target {
                Ok(fr) => self.b.ins().return_call(fr, &cargs),
                Err((addr, sr)) => self.b.ins().return_call_indirect(sr, addr, &cargs),
            };
            self.terminated = true;
            return;
        }
        if self.noret_trap && info.noret {
            self.noret_next = if self.st.invokes.get(op).is_some() { 2 } else { 1 };
        }
        let (inst, rs): (ir::Inst, Vals) = if let Some(&(catch, is_catch)) = self.st.invokes.get(op)
        {
            self.try_call(target, &cargs, catch, is_catch)
        } else {
            let inst = match target {
                Ok(fr) => self.b.ins().call(fr, &cargs),
                Err((addr, sr)) => self.b.ins().call_indirect(sr, addr, &cargs),
            };
            let rs: Vals = self.b.inst_results(inst).iter().copied().collect();
            if self.eh_data.is_some() && maythrow && !self.seh() {
                self.eh_check(None);
            }
            (inst, rs)
        };
        // `st.nnret` inference: a nonnull-returning callee's result is a
        // known-non-null pointer for jumpthread's null-test folds.
        if rs.len() == 1
            && callee_sym
                .as_deref()
                .is_some_and(|s| self.st.nnret.contains(s))
        {
            self.nonnull.insert(rs[0]);
        }
        // rustc's `nonnull` return attribute, per result leaf (a `&[T]`
        // pair's data pointer too, which `nnret` doesn't cover).
        if let Some(m) = callee_sym.as_deref().and_then(|s| self.st.funcs.get(s)).map(|f| f.ret_nonnull)
            && m != 0
            && *RETNN
        {
            for (k, &r) in rs.iter().enumerate().take(64) {
                if m & (1 << k) != 0 {
                    self.nonnull.insert(r);
                }
            }
        }
        // `info.nocap` carries rustc's `captures(none)` (Indirect params);
        // `st.nocapture` is our body-level inference, which also covers
        // `&`/`&mut` (Direct) params. `noalias` is NOT enough: a
        // `&'a mut self -> Entry<'a>`-style reborrow legally hands a
        // pointer into the slot back through the return value or an
        // out-param — a later call writing through it would bypass the
        // slot's writeback/reload sync. Only true no-capture flags the
        // CLIF arg a bounded use: no usable alias outlives the call.
        let own = callee_sym.as_ref().and_then(|s| self.st.nocapture.get(&s));
        // `PLIRON_NOCAP_CALLDBG=<callee substring>`: what this call's nocap
        // flags are built from.
        if let Some(want) = pliron_cfg::env_get("PLIRON_NOCAP_CALLDBG")
            && callee_sym.as_deref().is_some_and(|s| s.contains(want))
        {
            eprintln!(
                "nocap-calldbg: {:?} own={own:?} info.nocap={:?} csrc={csrc:?}",
                callee_sym.as_deref().map(|s| &s[..s.len().min(60)]),
                info.nocap
            );
        }
        // `PLIRON_SM_DROPNC=1`: drop glue ends its pointee's life — a pointer
        // it retained can't legally be used afterwards (LLVM's
        // lifetime-based stack coloring assumes the same), so its argument
        // is a bounded use for slotmerge/slotprom. Kept out of
        // `CallInfo::nocap`: SROA must not hand drop glue a copy.
        if pliron_cfg::env_is("PLIRON_SM_DROPNC", "1")
            && callee_sym.as_deref().is_some_and(|s| s.contains("4core3ptr9drop_glue"))
        {
            for (k, &s) in csrc.iter().enumerate() {
                if s == 0 {
                    self.nocap.insert((inst, k as u32), u64::MAX);
                }
            }
        }
        // The sret out-pointer (`csrc` 0) is a bounded use when the
        // callee can't retain it — kept out of `CallInfo::nocap`, which
        // SROA reads as "a fresh copy is unobservable" (backwards for a
        // return slot). Its extent is the return layout (`arg_extent[0]`).
        // Opt-in: the syncs it enables measured ~+1.7–4.7KB .text on
        // regex-syntax for no runtime gain.
        if info.sret_nocap && pliron_cfg::env_is("PLIRON_SRETNC", "1") {
            for (k, &s) in csrc.iter().enumerate() {
                if s == 0 {
                    let ext = info
                        .arg_extent
                        .as_ref()
                        .and_then(|x| x.first().map(|&(e, _)| e))
                        .filter(|&e| e > 0)
                        .unwrap_or(u64::MAX);
                    self.nocap.insert((inst, k as u32), ext);
                }
            }
        }
        if info.nocap.is_some() || own.is_some() {
            for (k, &s) in csrc.iter().enumerate() {
                let flagged = s != usize::MAX
                    && (info
                        .nocap
                        .as_ref()
                        .is_some_and(|nc| nc.get(s) == Some(&true))
                        || own.is_some_and(|o| o.contains(&(s as u32))));
                if flagged {
                    // `arg_extent` bounds the bytes the callee can reach
                    // through the operand; `u64::MAX` = unknown, sync the
                    // whole slot.
                    let ext = info
                        .arg_extent
                        .as_ref()
                        .and_then(|x| x.get(s).map(|&(e, _)| e))
                        .filter(|&e| e > 0)
                        .unwrap_or(u64::MAX);
                    self.nocap.insert((inst, k as u32), ext);
                }
            }
        }
        // `PLIRON_WRITEFX` (opt-in): write-clean arg positions — the callee
        // never writes through a load-free derivation of the operand
        // (`st.writefx`, the IPO depth-0 write-effects mask), or rustc
        // stamped the operand `readonly` (a frozen `&T`, or a deduced
        // read-only by-value param). Sound for keeping an isolated root's
        // memory across the call only together with the position's
        // `nocap` certification (no retention => no memory anywhere can
        // hold a pointer into the root for a depth-1+ write to ride).
        if pliron_cfg::env_is("PLIRON_WRITEFX", "1") {
            let wf = callee_sym.as_ref().and_then(|s| self.st.writefx.get(s)).copied();
            if wf.is_some() || info.arg_ro.is_some() || info.arg_byval_ro.is_some() {
                for (k, &s) in csrc.iter().enumerate() {
                    if s == usize::MAX {
                        continue;
                    }
                    let clean = (s < 64 && wf.is_some_and(|m| m & (1u64 << s) == 0))
                        || info.arg_ro.as_ref().is_some_and(|r| r.get(s) == Some(&true))
                        || info.arg_byval_ro.as_ref().is_some_and(|r| r.get(s) == Some(&true));
                    if clean {
                        self.wclean.insert((inst, k as u32));
                    }
                }
            }
        }
        if op.deref(ctx).get_num_results() > 0 {
            self.set(op, rs);
        }
    }

    /// `v` is a `stack_addr` (possibly under `+ const` adds) — i.e. a slot
    /// slotprom could promote. Used to pick scalar mem_chunks for slot
    /// copies: an i8x16 access spanning two i64 fields is a partial overlap
    /// that keeps the whole slot on memory.
    fn slot_derived(&self, v: ir::Value) -> bool {
        let mut v = v;
        for _ in 0..4 {
            v = self.b.func.dfg.resolve_aliases(v);
            let Some(i) = self.b.func.dfg.value_def(v).inst() else {
                return false;
            };
            match self.b.func.dfg.insts[i] {
                ir::InstructionData::StackAddr { .. } => return true,
                ir::InstructionData::Binary {
                    opcode: ir::Opcode::Iadd,
                    args,
                } => {
                    if self.iconst_i64(args[0]).is_some() {
                        v = args[1];
                    } else if self.iconst_i64(args[1]).is_some() {
                        v = args[0];
                    } else {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        false
    }

    fn iconst_i64(&self, v: ir::Value) -> Option<i64> {
        let v = self.b.func.dfg.resolve_aliases(v);
        let i = self.b.func.dfg.value_def(v).inst()?;
        match self.b.func.dfg.insts[i] {
            ir::InstructionData::UnaryImm {
                opcode: ir::Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    }

    /// Whether every use of a memcmp result tests it for equality with
    /// zero. Then only zero/nonzero is needed and the byte compares can skip
    /// their byte-order correction entirely.
    fn memcmp_zero_tests_only(&self, op: Ptr<Operation>) -> bool {
        if op.deref(self.ctx).get_num_results() == 0 {
            return false;
        }
        let r = op.deref(self.ctx).get_result(self.ctx, 0);
        let mut any = false;
        for u in r.uses_iter(self.ctx) {
            let uop = u.user_op();
            let Some(cmp) = Operation::get_op::<ICmpOp>(uop, self.ctx) else {
                return false;
            };
            use ICmpPredicateAttr as P;
            if !matches!(cmp.predicate(self.ctx), P::EQ | P::NE) {
                return false;
            }
            let idx = u.find_index(self.ctx);
            if idx > 1 {
                return false;
            }
            let other = uop.deref(self.ctx).get_operand(self.ctx, 1 - idx);
            if self.const_int(other) != Some(0) {
                return false;
            }
            any = true;
        }
        any
    }

    /// Constant-length `memcmp`/`bcmp` up to 16 bytes, inline as one or two
    /// overlapping power-of-two word compares. The two chunks of a non-power
    /// length overlap; once the first chunk compares equal, every byte in the
    /// overlap is equal too, so the first difference in the second chunk is
    /// the first difference of the original ranges. Loads are unaligned (the
    /// C ABI makes no alignment promise) and the integer compare is unsigned
    /// after restoring byte order on little-endian targets. Only the sign of
    /// the result is contractual, so -1/0/1 is a valid `memcmp` result.
    /// `bcmp`'s result contract (zero/nonzero) is weaker still.
    fn inline_memcmp_const(
        &mut self,
        op: Ptr<Operation>,
        pa: ir::Value,
        pb: ir::Value,
        n: i128,
        sym_is_bcmp: bool,
    ) -> bool {
        if !crate::pass_enabled("PLIRON_MEMFAST") || !(0..=16).contains(&n) {
            return false;
        }
        if n == 0 {
            let z = self.b.ins().iconst(clt::I32, 0);
            self.set1(op, z);
            return true;
        }
        let n = n as u64;
        let np = n.next_power_of_two();
        let w = (if np == n { n } else { np / 2 }).min(8);
        let ty = match w {
            1 => clt::I8,
            2 => clt::I16,
            4 => clt::I32,
            8 => clt::I64,
            _ => unreachable!("memcmp chunk width {w}"),
        };
        let mf = self.plain_mf(op);
        let zero_only = sym_is_bcmp || self.memcmp_zero_tests_only(op);
        let little = self.m.isa().endianness() == ir::Endianness::Little;
        let mut signs = Vec::new();
        let mut xors: Option<ir::Value> = None;
        for off in std::collections::BTreeSet::from([0, n - w]) {
            let (pa, pb) = if off == 0 {
                (pa, pb)
            } else {
                (self.b.ins().iadd_imm_s(pa, off as i64), self.b.ins().iadd_imm_s(pb, off as i64))
            };
            let mut x = self.b.ins().load(ty, mf, pa, 0);
            let mut y = self.b.ins().load(ty, mf, pb, 0);
            if zero_only {
                let mut d = self.b.ins().bxor(x, y);
                if ty != clt::I64 {
                    d = self.b.ins().uextend(clt::I64, d);
                }
                xors = Some(match xors {
                    Some(acc) => self.b.ins().bor(acc, d),
                    None => d,
                });
                continue;
            }
            if little && ty != clt::I8 {
                x = self.b.ins().bswap(x);
                y = self.b.ins().bswap(y);
            }
            let lt = self.b.ins().icmp(IntCC::UnsignedLessThan, x, y);
            let gt = self.b.ins().icmp(IntCC::UnsignedGreaterThan, x, y);
            let lt = self.b.ins().uextend(clt::I32, lt);
            let gt = self.b.ins().uextend(clt::I32, gt);
            signs.push(self.b.ins().isub(gt, lt));
        }
        if zero_only {
            let acc = xors.unwrap();
            let z = self.b.ins().iconst(clt::I64, 0);
            let ne = self.b.ins().icmp(IntCC::NotEqual, acc, z);
            let r = self.b.ins().uextend(clt::I32, ne);
            self.set1(op, r);
            return true;
        }
        let mut r = signs[0];
        if let Some(&second) = signs.get(1) {
            let z = self.b.ins().iconst(clt::I32, 0);
            let eq = self.b.ins().icmp(IntCC::Equal, r, z);
            r = self.b.ins().select(eq, second, r);
        }
        self.set1(op, r);
        true
    }

    /// Runtime-size copy: sizes in [k, 2k] (k = 16, or 8 without SIMD) are two
    /// overlapping k-byte moves, loads first so it is also a valid memmove; other
    /// sizes call libc. `PLIRON_MEMFAST=0` always calls libc.
    ///
    /// `small` (`PLIRON_MEMFAST_SMALL`): sizes below `k` are inline too —
    /// two overlapping 8- or 4-byte moves, or three byte moves for 1..3
    /// (first, middle, last), nothing for 0. Short strings (`push_str` of
    /// a tag, a word) never reach `[k, 2k]`, and the libc call costs more
    /// than the copy: its own size dispatch, and every value live across
    /// it pushed into a callee-saved register or a spill slot. LLVM gets
    /// the same effect from value-profiling the size (`MemOPSizeOpt`,
    /// -6% cycles on pulldown-cmark under its profile).
    /// `call_memcpy`/`call_memmove`, returning the call instruction so
    /// the lowering can certify the pointer operands nocapture.
    fn call_memcpymove(&mut self, memcpy: bool, dst: ir::Value, src: ir::Value, n: ir::Value) -> ir::Inst {
        let cfg = self.tcfg;
        let pt = cfg.pointer_type();
        let mut sig = Signature::new(cfg.default_call_conv);
        sig.params.push(AbiParam::new(pt));
        sig.params.push(AbiParam::new(pt));
        sig.params.push(AbiParam::new(pt));
        sig.returns.push(AbiParam::new(pt));
        let sig = self.b.import_signature(sig);
        let f = self.b.import_function(ir::ExtFuncData {
            name: ir::ExternalName::LibCall(if memcpy {
                ir::LibCall::Memcpy
            } else {
                ir::LibCall::Memmove
            }),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        self.b.ins().call(f, &[dst, src, n])
    }

    /// Emit a single guarded exact-size fast path (`if n == hot_sz`) for
    /// `PLIRON_PGO_MEMOP=1` + `PLIRON_PGO_USE`. Returns `(done, slow)` blocks
    /// with the cursor positioned inside `slow` so the caller emits the
    /// normal fallback and then calls `self.b.ins().jump(done, &[])`.
    fn emit_memop_copy_fast(
        &mut self,
        op: Ptr<Operation>,
        dst: ir::Value,
        src: ir::Value,
        n: ir::Value,
        hot_sz: u64,
    ) -> (ir::Block, ir::Block) {
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let done = self.b.create_block();
        let eq = self.b.ins().icmp_imm_u(IntCC::Equal, n, hot_sz as i64);
        self.b.ins().brif(eq, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        if hot_sz > 0 {
            let mf = self.plain_mf(op);
            let scalar = self.slot_derived(dst) || self.slot_derived(src);
            let wide_ok = !scalar && self.vec128 && crate::pass_enabled("PLIRON_SIMD");
            // Overlapping two-chunk copy covers non-power-of-two <= 32 with
            // zero inner branches; load all before storing so memmove is valid.
            let pair = match hot_sz {
                3 => Some((2i64, clt::I16)),
                5..=7 => Some((4, clt::I32)),
                9..=15 => Some((8, clt::I64)),
                17..=31 if wide_ok => Some((16, clt::I8X16)),
                _ => None,
            };
            if let Some((w, wt)) = pair {
                let off = (hot_sz as i64) - w;
                let v0 = self.b.ins().load(wt, mf, src, 0);
                let v1 = self.b.ins().load(wt, mf, src, off as i32);
                self.b.ins().store(mf, v0, dst, 0);
                self.b.ins().store(mf, v1, dst, off as i32);
            } else {
                let vals: Vec<_> = mem_chunks(hot_sz, wide_ok)
                    .into_iter()
                    .map(|(o, t)| (o, self.b.ins().load(t, mf, src, o)))
                    .collect();
                for (o, v) in vals {
                    self.b.ins().store(mf, v, dst, o);
                }
            }
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(slow);
        (done, slow)
    }

    fn emit_memop_set_fast(
        &mut self,
        op: Ptr<Operation>,
        dst: ir::Value,
        byte: u64,
        n: ir::Value,
        hot_sz: u64,
    ) -> ir::Block {
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let done = self.b.create_block();
        let eq = self.b.ins().icmp_imm_u(IntCC::Equal, n, hot_sz as i64);
        self.b.ins().brif(eq, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        if hot_sz > 0 {
            let mf = self.plain_mf(op);
            let scalar = self.slot_derived(dst);
            let wide_ok = !scalar && self.vec128 && crate::pass_enabled("PLIRON_SIMD");
            let mut splat = None;
            for (o, t) in mem_chunks(hot_sz, wide_ok) {
                let v = if t.is_vector() {
                    *splat.get_or_insert_with(|| {
                        let b = self.b.ins().iconst(clt::I8, byte as i64);
                        self.b.ins().splat(t, b)
                    })
                } else {
                    let pat = byte.wrapping_mul(0x0101_0101_0101_0101)
                        & (u64::MAX >> (64 - t.bits()));
                    self.b.ins().iconst(t, pat as i64)
                };
                self.b.ins().store(mf, v, dst, o);
            }
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(slow);
        done
    }

    fn call_small_copy_helper(
        &mut self,
        memcpy: bool,
        dst: ir::Value,
        src: ir::Value,
        n: ir::Value,
    ) {
        let idx = usize::from(memcpy);
        let fid = match self.small_copy_fids[idx] {
            Some(id) => id,
            None => {
                let pt = self.tcfg.pointer_type();
                let mut sig = Signature::new(self.cc);
                sig.params.push(AbiParam::new(pt));
                sig.params.push(AbiParam::new(pt));
                sig.params.push(AbiParam::new(pt));
                sig.returns.push(AbiParam::new(pt));
                let nm = if memcpy {
                    "__pliron_small_memcpy"
                } else {
                    "__pliron_small_memmove"
                };
                let id = self.m.declare_function(nm, Linkage::Local, &sig).unwrap();
                self.small_copy_fids[idx] = Some(id);
                id
            }
        };
        let fr = self.call_fref(fid);
        let inst = self.b.ins().call(fr, &[dst, src, n]);
        self.nocap.insert((inst, 0), u64::MAX);
        self.nocap.insert((inst, 1), u64::MAX);
    }

    /// Compact `small=true` inline expansion (`PLIRON_MEMFAST_COMPACT`):
    /// - Tests `n < k` first so `[0, k)` drops one compare/sub vs `m = n - k`
    ///   (faster on string-heavy crates like `syn`, `serde_json`, `toml`, and
    ///   `lz4_roundtrip`).
    /// - Uses `src_end = src + n` / `dst_end = dst + n` with negative
    ///   displacements (`-k`, `-8`, `-4`, `-1`) so Cranelift emits post-index
    ///   (ARM64) or SIB (x86-64) addressing with zero per-tier `n - w` subs.
    fn small_copy_or_call_compact(
        &mut self,
        memcpy: bool,
        dst: ir::Value,
        src: ir::Value,
        n: ir::Value,
        drop: u8,
    ) {
        let t = if crate::pass_enabled("PLIRON_SIMD") && self.vec128 {
            clt::I8X16
        } else {
            clt::I64
        };
        let k = t.bytes() as i64;
        let f = if self.st.notrap {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::new()
        };
        let (below_k, ge_k, fast, slow, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let lt = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, n, k);
        self.b.ins().brif(lt, below_k, &[], ge_k, &[]);

        // `n >= k`: `[k, 2k]` inline, `> 2k` libc.
        self.b.switch_to_block(ge_k);
        if drop & 8 != 0 {
            self.b.ins().jump(slow, &[]);
        } else {
            let gt = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, 2 * k);
            self.b.ins().brif(gt, slow, &[], fast, &[]);
        }

        self.b.switch_to_block(fast);
        let se_f = self.b.ins().iadd(src, n);
        let de_f = self.b.ins().iadd(dst, n);
        let v0 = self.b.ins().load(t, f, src, 0);
        let v1 = self.b.ins().load(t, f, se_f, -(k as i32));
        self.b.ins().store(f, v0, dst, 0);
        self.b.ins().store(f, v1, de_f, -(k as i32));
        self.b.ins().jump(done, &[]);

        // `n < k`: compute end pointers once for the `[8, 15]`, `[4, 7]`, `[1, 3]` tiers.
        self.b.switch_to_block(below_k);
        let src_end = self.b.ins().iadd(src, n);
        let dst_end = self.b.ins().iadd(dst, n);
        let mut widths: Vec<(i64, ir::Type)> = Vec::new();
        if k == 16 {
            widths.push((8, clt::I64));
        }
        widths.push((4, clt::I32));
        for (w, wt) in widths {
            let (hit, miss) = (self.b.create_block(), self.b.create_block());
            let ge = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, w);
            let dropped = drop & (if w == 8 { 4 } else { 2 }) != 0;
            self.b.ins().brif(ge, if dropped { slow } else { hit }, &[], miss, &[]);
            self.b.switch_to_block(hit);
            if dropped {
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(miss);
                continue;
            }
            let v0 = self.b.ins().load(wt, f, src, 0);
            let v1 = self.b.ins().load(wt, f, src_end, -(w as i32));
            self.b.ins().store(f, v0, dst, 0);
            self.b.ins().store(f, v1, dst_end, -(w as i32));
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(miss);
        }
        let some = self.b.create_block();
        self.b.ins().brif(n, if drop & 1 != 0 { slow } else { some }, &[], done, &[]);
        self.b.switch_to_block(some);
        if drop & 1 != 0 {
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(slow);
            let inst = self.call_memcpymove(memcpy, dst, src, n);
            self.nocap.insert((inst, 0), u64::MAX);
            self.nocap.insert((inst, 1), u64::MAX);
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(done);
            return;
        }
        let half = self.b.ins().ushr_imm_u(n, 1);
        let (sm, dm) = (self.b.ins().iadd(src, half), self.b.ins().iadd(dst, half));
        let b0 = self.b.ins().load(clt::I8, f, src, 0);
        let b1 = self.b.ins().load(clt::I8, f, sm, 0);
        let b2 = self.b.ins().load(clt::I8, f, src_end, -1);
        self.b.ins().store(f, b0, dst, 0);
        self.b.ins().store(f, b1, dm, 0);
        self.b.ins().store(f, b2, dst_end, -1);
        self.b.ins().jump(done, &[]);

        self.b.switch_to_block(slow);
        let inst = self.call_memcpymove(memcpy, dst, src, n);
        self.nocap.insert((inst, 0), u64::MAX);
        self.nocap.insert((inst, 1), u64::MAX);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }

    /// The inline copy's wide chunk in bytes: 16 with SIMD, else 8.
    fn memfast_k(&self) -> i64 {
        if crate::pass_enabled("PLIRON_SIMD") && self.vec128 { 16 } else { 8 }
    }

    /// `PLIRON_MEMFAST_STRIDE`: what `n` is known to be a multiple of
    /// (1 when the knob is off or nothing is known).
    fn memfast_stride(&self, n: ir::Value) -> u64 {
        if !crate::env_is("PLIRON_MEMFAST_STRIDE", "1") {
            return 1;
        }
        if let Some(s) = crate::env_get("PLIRON_MEMFAST_STRIDE_FORCE").and_then(|s| s.parse::<u64>().ok()) {
            return s.max(1);
        }
        clif_stride(&self.b.func.dfg, n, 4)
    }

    fn small_copy_or_call(
        &mut self,
        memcpy: bool,
        dst: ir::Value,
        src: ir::Value,
        n: ir::Value,
        small: bool,
        stride: u64,
        drop: u8,
    ) {
        // Does `[lo, hi]` hold a multiple of `stride`? The tiers are
        // `[1, 3]`, `[4, 7]`, `[8, 15]`, `[k, 2k]`: each at least as long as
        // every bound below it, so the dead ones are always the lowest.
        let live = |lo: i64, hi: i64| (lo as u64).div_ceil(stride) * stride <= hi as u64;
        if small
            && stride == 1
            && crate::env_is("PLIRON_MEMFAST_COMPACT", "1")
            && !crate::env_is("PLIRON_MEMFAST_MED", "1")
        {
            self.small_copy_or_call_compact(memcpy, dst, src, n, drop);
            return;
        }
        // `vec128`: without simd128 a wasm module may not carry the vector
        // memory ops the wide chunk emits (see the field's comment).
        let t = if crate::pass_enabled("PLIRON_SIMD") && self.vec128 {
            clt::I8X16
        } else {
            clt::I64
        };
        let k = t.bytes() as i64;
        let (fast, slow, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let m = self.b.ins().iadd_imm_s(n, -k);
        let c = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, m, k);
        if small {
            let f = if self.st.notrap { MemFlagsData::new().with_notrap() } else { MemFlagsData::new() };
            let tiny = self.b.create_block();
            self.b.ins().brif(c, fast, &[], tiny, &[]);
            self.b.switch_to_block(tiny);
            if !live(1, k - 1) {
                // No tier below `k` can run: 0 is done (as the tiers
                // would have), any other size outside [k, 2k] is libc's.
                self.b.ins().brif(n, slow, &[], done, &[]);
            } else {
                // Not in [k, 2k]: below k is ours, above 2k is libc's.
                let lt = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, n, k);
                let big = self.b.create_block();
                self.b.ins().brif(lt, big, &[], slow, &[]);
                self.b.switch_to_block(big);
                // Two overlapping `w`-byte moves cover [w, 2w).
                let mut widths: Vec<(i64, ir::Type)> = Vec::new();
                if k == 16 {
                    widths.push((8, clt::I64));
                }
                widths.push((4, clt::I32));
                widths.retain(|&(w, _)| live(w, (2 * w - 1).min(k - 1)));
                for (w, wt) in widths {
                    let (hit, miss) = (self.b.create_block(), self.b.create_block());
                    let ge = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, w);
                    self.b.ins().brif(ge, hit, &[], miss, &[]);
                    self.b.switch_to_block(hit);
                    let off = self.b.ins().iadd_imm_s(n, -w);
                    let (se, de) = (self.b.ins().iadd(src, off), self.b.ins().iadd(dst, off));
                    let v0 = self.b.ins().load(wt, f, src, 0);
                    let v1 = self.b.ins().load(wt, f, se, 0);
                    self.b.ins().store(f, v0, dst, 0);
                    self.b.ins().store(f, v1, de, 0);
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(miss);
                }
                if !live(1, 3) {
                    // Below the lowest live tier: 0 is done, anything else
                    // (no multiple of the stride) goes to libc.
                    self.b.ins().brif(n, slow, &[], done, &[]);
                } else {
                    // 0..3 bytes: first, middle and last byte cover 1, 2 and 3.
                    let some = self.b.create_block();
                    self.b.ins().brif(n, some, &[], done, &[]);
                    self.b.switch_to_block(some);
                    let half = self.b.ins().ushr_imm_u(n, 1);
                    let last = self.b.ins().iadd_imm_s(n, -1);
                    let (sm, dm) = (self.b.ins().iadd(src, half), self.b.ins().iadd(dst, half));
                    let (sl, dl) = (self.b.ins().iadd(src, last), self.b.ins().iadd(dst, last));
                    let b0 = self.b.ins().load(clt::I8, f, src, 0);
                    let b1 = self.b.ins().load(clt::I8, f, sm, 0);
                    let b2 = self.b.ins().load(clt::I8, f, sl, 0);
                    self.b.ins().store(f, b0, dst, 0);
                    self.b.ins().store(f, b1, dm, 0);
                    self.b.ins().store(f, b2, dl, 0);
                    self.b.ins().jump(done, &[]);
                }
            }
        } else {
            self.b.ins().brif(c, fast, &[], slow, &[]);
        }
        self.b.switch_to_block(fast);
        let (se, de) = (self.b.ins().iadd(src, m), self.b.ins().iadd(dst, m));
        // Same UB-on-invalid rule as `plain_mf`: a copy to/from invalid
        // memory is UB, so at -O the expanded accesses need no trap record.
        let f = if self.st.notrap {
            MemFlagsData::new().with_notrap()
        } else {
            MemFlagsData::new()
        };
        let v0 = self.b.ins().load(t, f, src, 0);
        let v1 = self.b.ins().load(t, f, se, 0);
        self.b.ins().store(f, v0, dst, 0);
        self.b.ins().store(f, v1, de, 0);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(slow);
        // `PLIRON_MEMFAST_MED=1` (opt-in): `(2k, 4k]` is four overlapping
        // k-byte moves instead of the libc call. Flat on the held-out
        // corpus (copies there are <= 2k or large) — kept for workloads
        // whose copies cluster in the band.
        if crate::env_is("PLIRON_MEMFAST_MED", "1") {
            let (mid, call) = (self.b.create_block(), self.b.create_block());
            let m4 = self.b.ins().iadd_imm_s(n, -2 * k);
            let c4 = self
                .b
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, m4, 2 * k);
            self.b.ins().brif(c4, mid, &[], call, &[]);
            self.b.switch_to_block(mid);
            // All loads before all stores: a valid memmove, same rule as
            // the `fast` arm.
            let f = if self.st.notrap {
                MemFlagsData::new().with_notrap()
            } else {
                MemFlagsData::new()
            };
            let (se4, de4) = (self.b.ins().iadd(src, m4), self.b.ins().iadd(dst, m4));
            let (v0, v1) = (
                self.b.ins().load(t, f, src, 0),
                self.b.ins().load(t, f, src, k as i32),
            );
            let (v2, v3) = (
                self.b.ins().load(t, f, se4, 0),
                self.b.ins().load(t, f, se4, k as i32),
            );
            self.b.ins().store(f, v0, dst, 0);
            self.b.ins().store(f, v1, dst, k as i32);
            self.b.ins().store(f, v2, de4, 0);
            self.b.ins().store(f, v3, de4, k as i32);
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(call);
        }
        let inst = self.call_memcpymove(memcpy, dst, src, n);
        // memcpy/memmove finish with their pointer operands before
        // returning: nothing usable is retained. Certify both pointer
        // positions nocapture so a copy through a frame temporary does
        // not by itself make the whole frame escape (in particular for
        // sibling-call formation after the temporary is dead).
        self.nocap.insert((inst, 0), u64::MAX);
        self.nocap.insert((inst, 1), u64::MAX);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }

    /// bf16 (carried as f16 bits) is the top half of an f32.
    fn bf16_to_f32(&mut self, x: ir::Value) -> ir::Value {
        let mf = MemFlagsData::new();
        let h = self.b.ins().bitcast(clt::I16, mf, x);
        let w = self.b.ins().uextend(clt::I32, h);
        let w = self.b.ins().ishl_imm_u(w, 16);
        self.b.ins().bitcast(clt::F32, mf, w)
    }

    /// `i16x8` bf16 leaves <-> `f32x4` leaves (two per bf16 leaf, low lanes first).
    fn vcast_bf16(&mut self, ext: bool, xs: &[ir::Value]) -> Vals {
        let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
        let mut out = Vals::new();
        if ext {
            for &x in xs {
                for hi in [false, true] {
                    let w = if hi {
                        self.b.ins().uwiden_high(x)
                    } else {
                        self.b.ins().uwiden_low(x)
                    };
                    let w = self.b.ins().ishl_imm_u(w, 16);
                    out.push(self.b.ins().bitcast(clt::F32X4, mf, w));
                }
            }
        } else {
            for p in xs.chunks(2) {
                if self.fn_has_bf16 {
                    let h = self.b.ins().fvdemote_bf16_pair(p[0], p[1]);
                    out.push(self.b.ins().bitcast(clt::I16X8, mf, h));
                } else {
                    let lo = self.f32x4_to_bf16_bits(p[0]);
                    let hi = self.f32x4_to_bf16_bits(p[1]);
                    out.push(self.b.ins().unarrow(lo, hi));
                }
            }
        }
        out
    }

    /// `f32_to_bf16` on four lanes, leaving each result in the low half of an i32.
    fn f32x4_to_bf16_bits(&mut self, f: ir::Value) -> ir::Value {
        let mf = MemFlagsData::new().with_endianness(ir::Endianness::Little);
        let k = |b: &mut Self, c: i64| {
            let c = b.b.ins().iconst(clt::I32, c);
            b.b.ins().splat(clt::I32X4, c)
        };
        let (one, half, quiet) = (k(self, 1), k(self, 0x7fff), k(self, 0x40));
        let w = self.b.ins().bitcast(clt::I32X4, mf, f);
        let hi = self.b.ins().ushr_imm_u(w, 16);
        let odd = self.b.ins().band(hi, one);
        let r = self.b.ins().iadd(w, half);
        let r = self.b.ins().iadd(r, odd);
        let r = self.b.ins().ushr_imm_u(r, 16);
        let nan = self.b.ins().fcmp(FloatCC::Unordered, f, f);
        let q = self.b.ins().bor(hi, quiet);
        self.b.ins().bitselect(nan, q, r)
    }

    /// Reinterpret a lane between same-width int/float types (bf16 lanes of
    /// `i16x8` leaves are F16 scalars).
    fn as_lane(&mut self, x: ir::Value, want: ClType) -> ir::Value {
        let t = self.b.func.dfg.value_type(x);
        if t != want && t.bits() == want.bits() {
            self.bitcast_to(want, x)
        } else {
            x
        }
    }

    /// f32 -> bf16, round-to-nearest-even; NaN stays a quiet NaN.
    fn f32_to_bf16(&mut self, f: ir::Value) -> ir::Value {
        if self.fn_has_bf16 {
            return self.b.ins().a64_bfcvt(f);
        }
        let mf = MemFlagsData::new();
        let w = self.b.ins().bitcast(clt::I32, mf, f);
        let hi = self.b.ins().ushr_imm_u(w, 16);
        let odd = self.b.ins().band_imm_u(hi, 1);
        let r = self.b.ins().iadd_imm_u(w, 0x7fff);
        let r = self.b.ins().iadd(r, odd);
        let r = self.b.ins().ushr_imm_u(r, 16);
        let nan = self.b.ins().fcmp(FloatCC::Unordered, f, f);
        let q = self.b.ins().bor_imm_u(hi, 0x40);
        let r = self.b.ins().select(nan, q, r);
        let h = self.b.ins().ireduce(clt::I16, r);
        self.b.ins().bitcast(clt::F16, mf, h)
    }

    /// f16 -> f32: F16C `vcvtph2ps` when the host enables it, else compiler-builtins.
    fn h2f(&mut self, x: ir::Value) -> ir::Value {
        if crate::types::F16C.load(std::sync::atomic::Ordering::Relaxed) {
            self.b.ins().fpromote(clt::F32, x)
        } else {
            self.libcall("__extendhfsf2", &[clt::F16], &[clt::F32], &[x])[0]
        }
    }

    /// f32 -> f16 (round to nearest even), F16C `vcvtps2ph` when enabled.
    fn f2h(&mut self, x: ir::Value) -> ir::Value {
        if crate::types::F16C.load(std::sync::atomic::Ordering::Relaxed) {
            self.b.ins().fdemote(clt::F16, x)
        } else {
            self.libcall("__truncsfhf2", &[clt::F32], &[clt::F16], &[x])[0]
        }
    }

    /// Float binop by name; f16 widens to f32 unless native scalar fp16 is on.
    fn fbin(&mut self, k: &str, x: ir::Value, y: ir::Value) -> ir::Value {
        let t = self.b.func.dfg.value_type(x);
        let h = t == clt::F16 && !self.fn_has_fp16;
        let (x, y) = if h {
            let x = self.h2f(x);
            let y = self.h2f(y);
            (x, y)
        } else {
            (x, y)
        };
        let i = self.b.ins();
        let r = match k {
            "fadd" => i.fadd(x, y),
            "fsub" => i.fsub(x, y),
            "fmul" => i.fmul(x, y),
            "fmax" => i.fmax(x, y),
            _ => i.fmin(x, y),
        };
        if h { self.f2h(r) } else { r }
    }

    /// Every scalar lane of `v`, across its leaves.
    fn lanes_of(&mut self, v: Value) -> Vec<ir::Value> {
        let mut out = Vec::new();
        let et = match classify(self.ctx, v.get_type(self.ctx)) {
            TyK::Vector(e, _) => self.ty_leaves(e).first().map(|x| x.1),
            _ => None,
        };
        for x in self.get(v) {
            let t = self.b.func.dfg.value_type(x);
            if t.is_vector() {
                for i in 0..t.lane_count() {
                    let l = self.b.ins().extractlane(x, i as u8);
                    out.push(et.map_or(l, |et| self.as_lane(l, et)));
                }
            } else {
                out.push(x);
            }
        }
        out
    }

    /// `llvm.vector.reduce.<k>`: sequential fold (the ordered form for fadd/fmul).
    fn vec_reduce(&mut self, op: Ptr<Operation>, k: &str, opnds: &[Value]) {
        let ordered = matches!(k, "fadd" | "fmul");
        let vt = opnds[ordered as usize].get_type(self.ctx);
        let bf = vt
            .deref(self.ctx)
            .downcast_ref::<pliron_llvm::types::VectorType>()
            .is_some_and(|v| {
                v.elem_type()
                    .deref(self.ctx)
                    .is::<pliron::builtin::types::BF16Type>()
            });
        let mut acc = ordered.then(|| self.get1(opnds[0]));
        let mut lanes = self.lanes_of(opnds[ordered as usize]);
        if bf {
            // Reduce in f32, round once.
            acc = acc.map(|a| self.bf16_to_f32(a));
            lanes = lanes.into_iter().map(|x| self.bf16_to_f32(x)).collect();
        }
        for x in lanes {
            let Some(a) = acc else {
                acc = Some(x);
                continue;
            };
            let i = self.b.ins();
            acc = Some(match k {
                "add" => i.iadd(a, x),
                "mul" => i.imul(a, x),
                "and" => i.band(a, x),
                "or" => i.bor(a, x),
                "xor" => i.bxor(a, x),
                "smax" => i.smax(a, x),
                "smin" => i.smin(a, x),
                "umax" => i.umax(a, x),
                "umin" => i.umin(a, x),
                "fadd" | "fmul" | "fmax" | "fmin" => {
                    acc = Some(self.fbin(k, a, x));
                    continue;
                }
                _ => panic!("pliron->cranelift: unsupported intrinsic llvm.vector.reduce.{k}"),
            });
        }
        let r = acc.expect("llvm.vector.reduce of an empty vector");
        let r = if bf { self.f32_to_bf16(r) } else { r };
        self.set1(op, r);
    }

    /// `llvm.is.fpclass(x, mask)` on the IEEE bit pattern; mask bits are
    /// snan, qnan, -inf, -normal, -subnormal, -0, +0, +subnormal, +normal, +inf.
    fn is_fpclass(&mut self, x: ir::Value, m: u32) -> ir::Value {
        let t = self.b.func.dfg.value_type(x);
        let mb: u32 = match t {
            clt::F16 => 10,
            clt::F32 => 23,
            clt::F64 => 52,
            _ => panic!("pliron->cranelift: llvm.is.fpclass on {t}"),
        };
        let it = ClType::int(t.bits() as u16).unwrap();
        let w = t.bits();
        let bits = self.b.ins().bitcast(it, MemFlagsData::new(), x);
        let absm = (1u128 << (w - 1)) - 1;
        let inf = ((1u128 << (w - 1 - mb)) - 1) << mb;
        let quiet = 1u128 << (mb - 1);
        let minnorm = 1u128 << mb;
        let c = |s: &mut Self, v: u128| s.iconst_any(it, v);
        let am = c(self, absm);
        let abs = self.b.ins().band(bits, am);
        let (ci, cq, cm, z) = (
            c(self, inf),
            c(self, inf | quiet),
            c(self, minnorm),
            c(self, 0),
        );
        let ins = |s: &mut Self, cc, a, b| s.b.ins().icmp(cc, a, b);
        let nan = ins(self, IntCC::UnsignedGreaterThan, abs, ci);
        let notq = ins(self, IntCC::UnsignedLessThan, abs, cq);
        let snan = self.b.ins().band(nan, notq);
        let qnan = ins(self, IntCC::UnsignedGreaterThanOrEqual, abs, cq);
        let isinf = ins(self, IntCC::Equal, abs, ci);
        let zero = ins(self, IntCC::Equal, abs, z);
        let nz = ins(self, IntCC::NotEqual, abs, z);
        let lt_min = ins(self, IntCC::UnsignedLessThan, abs, cm);
        let sub = self.b.ins().band(nz, lt_min);
        let ge_min = ins(self, IntCC::UnsignedGreaterThanOrEqual, abs, cm);
        let lt_inf = ins(self, IntCC::UnsignedLessThan, abs, ci);
        let norm = self.b.ins().band(ge_min, lt_inf);
        let neg = ins(self, IntCC::SignedLessThan, bits, z);
        let pos = ins(self, IntCC::SignedGreaterThanOrEqual, bits, z);
        let classes = [
            (snan, None),
            (qnan, None),
            (isinf, Some(neg)),
            (norm, Some(neg)),
            (sub, Some(neg)),
            (zero, Some(neg)),
            (zero, Some(pos)),
            (sub, Some(pos)),
            (norm, Some(pos)),
            (isinf, Some(pos)),
        ];
        let mut r = self.b.ins().iconst(clt::I8, 0);
        for (bit, (cls, sign)) in classes.into_iter().enumerate() {
            if m & (1 << bit) == 0 {
                continue;
            }
            let v = match sign {
                Some(sg) => self.b.ins().band(cls, sg),
                None => cls,
            };
            r = self.b.ins().bor(r, v);
        }
        r
    }

    /// Float `atomicrmw` via the same-width integer: xchg directly, the
    /// arithmetic kinds as a load + compare-and-swap retry loop.
    fn float_rmw(
        &mut self,
        k: pliron_llvm::attributes::AtomicRmwKindAttr,
        p: ir::Value,
        v: ir::Value,
    ) -> ir::Value {
        use pliron_llvm::attributes::AtomicRmwKindAttr as KA;
        let t = self.b.func.dfg.value_type(v);
        let it = ClType::int(t.bits() as u16).unwrap();
        let (mf, tr) = (MemFlagsData::new(), MemFlagsData::trusted());
        if matches!(k, KA::Xchg) {
            let vi = self.b.ins().bitcast(it, mf, v);
            let r = self
                .b
                .ins()
                .atomic_rmw(it, tr, ir::AtomicRmwOp::Xchg, p, vi);
            return self.b.ins().bitcast(t, mf, r);
        }
        let retry = self.b.create_block();
        let done = self.b.create_block();
        self.b.ins().jump(retry, &[]);
        self.b.switch_to_block(retry);
        let old = self.b.ins().atomic_load(it, tr, p);
        let of = self.b.ins().bitcast(t, mf, old);
        let nf = match k {
            KA::FAdd => self.fbin("fadd", of, v),
            KA::FSub => self.fbin("fsub", of, v),
            KA::FMax => self.fbin("fmax", of, v),
            KA::FMin => self.fbin("fmin", of, v),
            k => panic!("pliron->cranelift: atomicrmw {k:?} on {t}"),
        };
        let ni = self.b.ins().bitcast(it, mf, nf);
        let got = self.b.ins().atomic_cas(tr, p, old, ni);
        let ok = self.b.ins().icmp(IntCC::Equal, got, old);
        self.b.ins().brif(ok, done, &[], retry, &[]);
        self.b.switch_to_block(done);
        of
    }

    fn lower_intrinsic(&mut self, op: Ptr<Operation>, opnds: &[Value]) {
        let name = self.st.intrinsics[op].as_str();
        if name.starts_with("pliron.v") {
            let rl = self.ty_leaves(self.res_ty(op)).len();
            let k = opnds
                .iter()
                .map(|v| self.get(*v).len())
                .fold(rl, usize::max);
            if k > 1 {
                return self.split_vec_op(op, name, opnds, k);
            }
        }
        if let Some(k) = name.strip_prefix("llvm.vector.reduce.") {
            return self.vec_reduce(op, k, opnds);
        }
        if name == "llvm.is.fpclass" {
            let x = self.get1(opnds[0]);
            let m = self
                .const_int(opnds[1])
                .expect("llvm.is.fpclass: non-constant mask");
            let r = self.is_fpclass(x, m as u32);
            return self.set1(op, r);
        }
        if name == "llvm.assume" {
            // The condition holds here, as a fact on a branch edge: the
            // other edge is the `unreachable` trap. The CLIF passes read
            // it like any dominating test (`vrp0`), and `unreach` drops
            // the branch. The frontend only emits the op for conditions
            // those passes use (`intrinsic.rs::assume_range`).
            let c = self.get1(opnds[0]);
            let ok = self.b.create_block();
            let dead = self.b.create_block();
            self.b.set_cold_block(dead);
            self.b.ins().brif(c, ok, &[], dead, &[]);
            self.b.switch_to_block(dead);
            self.b.ins().trap(TrapCode::unwrap_user(2));
            self.b.switch_to_block(ok);
            return;
        }
        if matches!(name, "llvm.lifetime.start" | "llvm.lifetime.end") {
            // `PLIRON_LTUNDEF=1`: outside its lifetime a local's bytes are
            // undefined, so a promoted alloca's variables restart at zero
            // here. That ends the previous value's live range: it no longer
            // flows around a loop into the next iteration's join, where it
            // would sit in a block param (and, across calls, a spill slot)
            // that no read can legally observe. Only in loops where that
            // costs something (`lt_loop_blocks`: a call, or more restarted
            // variables than registers): elsewhere the carried value costs
            // at most a register, while the zero is a new input at the join
            // that can keep jump threading from removing a test
            // (`tokenize`'s per-char `None` check, 5.02 -> 5.88 ms;
            // docs/history/2026-10-31-tokenize.md). `PLIRON_LTUNDEF_ALL=1`
            // restores zeros at every marker.
            let in_lt_loop = op
                .deref(self.ctx)
                .get_parent_block()
                .is_some_and(|pb| self.ltloops.contains(&pb));
            if self.ltundef && self.b.current_block().is_some() {
                // The marker's own alloca when it was promoted whole, and
                // the promoted slices SROA split off it (`lt_slices`). One
                // zero per type serves every variable the marker restarts.
                let own = self.vars.get(&opnds[1]).cloned();
                let mut cand: Vec<Value> = Vec::new();
                if own.is_some() {
                    cand.push(opnds[1]);
                }
                if let Some(sl) = self.st.lt_slices.get(opnds[1]) {
                    for &s in sl.clone().iter() {
                        if self.vars.contains_key(&s) {
                            cand.push(s);
                        }
                    }
                }
                let mut vars = Vec::new();
                if in_lt_loop {
                    // A restart is invisible only when the marker bounds the
                    // object's reads: rustc can write a temp before its
                    // `lifetime.start` and read it inside the window, and the
                    // physical bytes stay defined (`lt_marker_bounded`).
                    for a in cand {
                        if pliron_ir_opt::sroa::lt_marker_bounded(
                            self.ctx,
                            self.st,
                            &mut self.ltdom,
                            a,
                            op,
                        ) && let Some(vs) = self.vars.get(&a)
                        {
                            vars.extend(vs.iter().copied());
                        }
                    }
                }
                let mut zeros: SmallVec<[(ClType, ir::Value); 4]> = SmallVec::new();
                for (var, t) in vars {
                    let z = match zeros.iter().find(|(zt, _)| *zt == t) {
                        Some(&(_, z)) => z,
                        None => {
                            let z = self.iconst_any(t, 0);
                            zeros.push((t, z));
                            self.undef.push(z);
                            if let Some(i) = self.b.func.dfg.value_def(z).inst() {
                                // `iconcat` for i128: its two iconsts too.
                                self.ltzero.insert(i);
                                for &a in self.b.func.dfg.inst_args(i) {
                                    if let Some(ai) = self.b.func.dfg.value_def(a).inst() {
                                        self.ltzero.insert(ai);
                                    }
                                }
                            }
                            z
                        }
                    };
                    self.b.def_var(var, z);
                }
                if own.is_some() {
                    return;
                }
            }
            // Not code — a storage-liveness marker. Record where it lands:
            // the instruction just emitted before it is the anchor (the
            // marker sits between it and whatever comes next), and the
            // block is the fallback if that instruction doesn't survive
            // the pass pipeline. The pointer stays a pliron value: an
            // inlined alloca may not be lowered yet, and materializing it
            // here would panic.
            if let Some(b) = self.b.current_block() {
                let mut anchor = self.b.func.layout.last_inst(b);
                // The anchor has to stay where it is: an instruction the
                // egraph treats as pure (a `stack_addr`, an `iadd`, a
                // read-only load; `marker_can_step_over`) is taken out of
                // the layout and put back at its first use, and the marker
                // would move with it. A
                // start marker whose anchor sank below the slot's first
                // writes declared them dead (`HashSet::symmetric_difference`
                // at opt-level 0: the entry block's markers were anchored
                // on the last alloca's `stack_addr`, which sank to the call
                // 28 instructions later, and slotmerge gave the live slot
                // to another value). Pure instructions touch no memory, so
                // stepping back over them leaves the marker at the same
                // place among the slot's accesses. `PLIRON_LT_PINANCHOR=0`
                // restores the old anchors.
                let pin = crate::pass_enabled("PLIRON_LT_PINANCHOR");
                while let Some(i) = anchor.filter(|&i| {
                    self.ltzero.contains(&i) || (pin && marker_can_step_over(self.b.func, i))
                }) {
                    anchor = self.b.func.layout.prev_inst(i);
                }
                let size = self.const_int(opnds[0]);
                self.lifetimes
                    .push((opnds[1], size, anchor, b, name == "llvm.lifetime.start"));
            }
            return;
        }
        if crate::scalarize::LEAFWISE_INTRINSICS.contains(&name)
            && (!matches!(
                name,
                "llvm.minnum" | "llvm.maxnum" | "llvm.minimumnum" | "llvm.maximumnum"
            ) || fminmax_on())
        {
            let ls: Vec<Vals> = opnds.iter().map(|v| self.get(*v)).collect();
            // Per piece: 128-bit (and wider) SIMD leaves, or a vector whose
            // type flattens to f32/f64 lanes (`PLIRON_VEC_FMA` keeps
            // `simd_fma` as one vector `llvm.fma` whatever the width: x64's
            // `<16 x f32>` without wide leaves is 16 scalars, which reached
            // `get1` below).
            let tys: Vec<_> = ls[0]
                .iter()
                .map(|x| self.b.func.dfg.value_type(*x))
                .collect();
            if tys.iter().all(|t| t.bits() >= 128)
                || (tys.len() > 1 && tys.iter().all(|&t| t == clt::F32 || t == clt::F64))
            {
                let r: Vals = (0..ls[0].len())
                    .map(|j| {
                        let x: Vec<_> = ls.iter().map(|l| l[j]).collect();
                        if matches!(
                            name,
                            "llvm.minnum" | "llvm.maxnum" | "llvm.minimumnum" | "llvm.maximumnum"
                        ) {
                            let is_max = matches!(name, "llvm.maxnum" | "llvm.maximumnum");
                            let quiet = matches!(name, "llvm.minimumnum" | "llvm.maximumnum");
                            return self.fminmax_num(is_max, quiet, x[0], x[1]);
                        }
                        let i = self.b.ins();
                        match name {
                            "llvm.fmuladd"
                                if !self.fn_has_fma && crate::env_is("PLIRON_FMULADD_SPLIT", "1") =>
                            {
                                let p = i.fmul(x[0], x[1]);
                                self.b.ins().fadd(p, x[2])
                            }
                            "llvm.fma" | "llvm.fmuladd" => i.fma(x[0], x[1], x[2]),
                            "llvm.sqrt" => i.sqrt(x[0]),
                            "llvm.fabs" => i.fabs(x[0]),
                            "llvm.floor" => i.floor(x[0]),
                            "llvm.ceil" => i.ceil(x[0]),
                            "llvm.trunc" => i.trunc(x[0]),
                            "llvm.roundeven" => i.nearest(x[0]),
                            "llvm.minimum" => i.fmin(x[0], x[1]),
                            _ => i.fmax(x[0], x[1]),
                        }
                    })
                    .collect();
                return self.set(op, r);
            }
        }
        let a: Vec<ir::Value> = opnds.iter().map(|v| self.get1(*v)).collect();
        let r = match name {
            "pliron.eh.exn" => {
                if self.eh_data.is_some() {
                    // Emulated EH: deliver the in-flight exception and clear
                    // the flag. COFF's TLS word stores exn at +8; wasm's
                    // linker-synthesized {flag, exn} word stores it at +4.
                    let tls = self.eh_tls();
                    let exn_off = if self.wasm { 4 } else { 8 };
                    let exn = self.b.ins().load(
                        self.tcfg.pointer_type(),
                        MemFlagsData::new(),
                        tls,
                        exn_off,
                    );
                    let z = self.b.ins().iconst(clt::I32, 0);
                    self.b.ins().store(MemFlagsData::new(), z, tls, 0);
                    exn
                } else {
                    self.b.use_var(self.exn.unwrap())
                }
            }
            "pliron.va.buf" => self.va_buf.unwrap_or_else(|| {
                panic!(
                    "pliron.va.buf in a non-variadic function {}",
                    CUR_FN.with(|c| c.borrow().clone())
                )
            }),
            "llvm.memcpy" | "llvm.memmove" => {
                if let Some(n) = self
                    .const_int(opnds[2])
                    .filter(|n| (0..=small_mem_cap(self.wasm, self.st.target.is_x64())).contains(n))
                {
                    // Load everything before storing, so this is also a valid memmove.
                    let mf = self.plain_mf(op);
                    // A wide chunk spanning two same-size slot fields blocks
                    // slotprom field splitting — use scalar chunks when the
                    // copy touches a stack slot.
                    let scalar = self.slot_derived(a[0]) || self.slot_derived(a[1]);
                    let vals: Vec<_> = mem_chunks(n as u64, !scalar && self.vec128)
                        .into_iter()
                        .map(|(o, t)| (o, self.b.ins().load(t, mf, a[1], o)))
                        .collect();
                    for (o, v) in vals {
                        self.b.ins().store(mf, v, a[0], o);
                    }
                    return;
                }
                let mf_cold = crate::env_is("PLIRON_MEMFAST_NOCOLD", "1")
                    && self
                        .b
                        .current_block()
                        .is_some_and(|cb| self.b.func.layout.is_cold(cb));
                let memop_done = if crate::pgo::memop_on()
                    && !self.st.volatile.contains(op)
                    && self.b.func.dfg.value_type(a[2]) == clt::I64
                    && let Some(&(hot_sz, _)) = self.st.memop_hints.get(op)
                    && hot_sz <= 128
                {
                    Some(self.emit_memop_copy_fast(op, a[0], a[1], a[2], hot_sz).0)
                } else {
                    None
                };
                if crate::pass_enabled("PLIRON_MEMFAST")
                    && !mf_cold
                    && !self.st.volatile.contains(op)
                    && self.b.func.dfg.value_type(a[2]) == clt::I64
                {
                    // `PLIRON_MEMFAST_SMALL=1`: every runtime-size copy;
                    // `=hot`: only where the profile's count for this
                    // block reaches its hot count.
                    // Default without a profile: `loop` (2026-11-13: 0.980
                    // time on the held-out programs for +0.5% code);
                    // `=0` turns it off.
                    let small = match pliron_cfg::pgo_knob("PLIRON_MEMFAST_SMALL", "hotloop").or(Some("loop")) {
                        // The bundle's value: what `hot` takes, and what
                        // the no-profile default (`loop`) takes unless
                        // the profile saw the block never run. A profiled
                        // build must not inline fewer of these than a
                        // plain one (rust-protobuf, rust-json).
                        Some("hotloop") => {
                            let b = op.deref(self.ctx).get_parent_block();
                            let c = b.and_then(|b| crate::pgo::block_count(self.st, b));
                            c.zip(self.st.prof_hot).is_some_and(|(c, h)| c >= h)
                                || ((self.small_fn || b.is_some_and(|b| self.cycles.contains(&b))) && c != Some(0))
                        }
                        Some("1") => true,
                        Some("hot") => op
                            .deref(self.ctx)
                            .get_parent_block()
                            .and_then(|b| crate::pgo::block_count(self.st, b))
                            .zip(self.st.prof_hot)
                            .is_some_and(|(c, h)| c >= h),
                        // `=warm`: every block the profile saw run (a
                        // block without a count is treated as run): the
                        // speed of `=1` without growing code that never
                        // executes.
                        Some("warm") => op
                            .deref(self.ctx)
                            .get_parent_block()
                            .and_then(|b| crate::pgo::block_count(self.st, b))
                            .is_none_or(|c| c > 0),
                        // `=loop`: no profile needed — copies on a CFG
                        // cycle of this function (after inlining). Most
                        // of `=1`'s speed for a fraction of its size.
                        Some("loop") => {
                            self.small_fn
                                || op.deref(self.ctx).get_parent_block().is_some_and(|b| self.cycles.contains(&b))
                        }
                        _ => false,
                    };
                    let in_cycle = op
                        .deref(self.ctx)
                        .get_parent_block()
                        .is_some_and(|b| self.cycles.contains(&b));
                    // `PLIRON_MEMFAST_OUTLINE` (default-off): outline the
                    // runtime-size copy diamond to a shared per-CGU
                    // `__pliron_small_{memcpy,memmove}` helper.
                    //   =1: `small` non-cycle sites only (`small_fn`)
                    //   =2: all `small` sites (including loops)
                    //   =3: all runtime-size sites (including `small=false`)
                    //   =4: all non-cycle runtime-size sites (loops stay inline)
                    let outline = if !self.wasm {
                        match crate::env_get("PLIRON_MEMFAST_OUTLINE") {
                            Some("1") => small && !in_cycle,
                            Some("2") => small,
                            Some("3") => true,
                            Some("4") => !in_cycle,
                            _ => false,
                        }
                    } else {
                        false
                    };
                    // `PLIRON_TRACE=pliron::memfast=debug` (reporting only):
                    // one census line per runtime-size copy site, with the
                    // static facts a count-free outlining rule could use
                    // (docs/history/2026-12-21-pgo-size-scoping.md).
                    if tracing::enabled!(target: "pliron::memfast", tracing::Level::DEBUG) {
                        let blk = op.deref(self.ctx).get_parent_block();
                        let cnt = blk.and_then(|b| crate::pgo::block_count(self.st, b));
                        let cold_blk = self.b.current_block().is_some_and(|cb| self.b.func.layout.is_cold(cb));
                        let fn_cold = CUR_FN.with(|c| self.st.funcs.get(c.borrow().as_str()).is_some_and(|f| f.cold));
                        let stride = clif_stride(&self.b.func.dfg, a[2], 4);
                        CUR_FN.with(|c| {
                            tracing::debug!(
                                target: "pliron::memfast",
                                "site\t{}\t{}\tsmall={}\tcyc={}\tsmallfn={}\tcoldblk={}\tcoldfn={}\tstride={}\tcount={:?}\thot={:?}\toutline={}",
                                c.borrow(),
                                if name == "llvm.memcpy" { "memcpy" } else { "memmove" },
                                small as u8,
                                in_cycle as u8,
                                self.small_fn as u8,
                                cold_blk as u8,
                                fn_cold as u8,
                                stride,
                                cnt,
                                self.st.prof_hot,
                                outline as u8
                            )
                        });
                    }
                    // `PLIRON_MEMFAST_STRIDE`: `n` is a known multiple of
                    // `stride` (`len * size_of::<T>()`), so a tier holding
                    // no multiple of it never runs. Over `2k` no inline
                    // tier can run: the plain libc call, as LLVM emits.
                    // Only a size hint: every size a dropped tier covered
                    // still reaches the libc call, so a wrong stride
                    // costs speed, never correctness.
                    // `PLIRON_MEMFAST_STRIDE_FORCE=<s>` (test probe)
                    // claims `s` at every site.
                    let stride = self.memfast_stride(a[2]);
                    // `PLIRON_MEMFAST_BARE` (default on, not on x86-64): a
                    // site that takes no small tiers is the plain libc call,
                    // as LLVM emits, instead of `[k, 2k]` inline in front
                    // of it. x86-64 keeps the tier: appbench exact
                    // instructions with it are mixed there (toml +0.34%,
                    // syn +0.15%, hashbrown -0.63%;
                    // `PLIRON_MEMFAST_BARE_X64=1` turns it on).
                    let bare = !small
                        && crate::env_is("PLIRON_MEMFAST_BARE", "1")
                        && (!self.st.target.is_x64() || crate::env_is("PLIRON_MEMFAST_BARE_X64", "1"));
                    if bare || stride > 2 * self.memfast_k() as u64 {
                        // A `small` site kept 0 out of libc (the tiers end
                        // in `n == 0`); it still does, one test instead of
                        // the tiers. Elsewhere 0 always reached libc.
                        let done = small.then(|| {
                            let (call, done) = (self.b.create_block(), self.b.create_block());
                            self.b.ins().brif(a[2], call, &[], done, &[]);
                            self.b.switch_to_block(call);
                            done
                        });
                        let inst = self.call_memcpymove(name == "llvm.memcpy", a[0], a[1], a[2]);
                        self.nocap.insert((inst, 0), u64::MAX);
                        self.nocap.insert((inst, 1), u64::MAX);
                        if let Some(done) = done {
                            self.b.ins().jump(done, &[]);
                            self.b.switch_to_block(done);
                        }
                    } else if outline {
                        self.call_small_copy_helper(name == "llvm.memcpy", a[0], a[1], a[2]);
                    } else {
                        // `PLIRON_MEMFAST_DROP=<mask>` (measurement probe):
                        // at sites outside a cycle, the compact tiers in the
                        // mask call libc instead (1 `[1,3]`, 2 `[4,7]`,
                        // 4 `[8,15]`, 8 `[k,2k]`).
                        let drop = if in_cycle {
                            0
                        } else {
                            crate::env_get("PLIRON_MEMFAST_DROP").and_then(|s| s.parse().ok()).unwrap_or(0)
                        };
                        self.small_copy_or_call(name == "llvm.memcpy", a[0], a[1], a[2], small, stride, drop);
                    }
                    if let Some(done) = memop_done {
                        self.b.ins().jump(done, &[]);
                        self.b.switch_to_block(done);
                    }
                    return;
                }
                let inst = self.call_memcpymove(name == "llvm.memcpy", a[0], a[1], a[2]);
                self.nocap.insert((inst, 0), u64::MAX);
                self.nocap.insert((inst, 1), u64::MAX);
                if let Some(done) = memop_done {
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(done);
                }
                return;
            }
            "llvm.memset" => {
                let n = self
                    .const_int(opnds[2])
                    .filter(|n| (0..=small_mem_cap(self.wasm, self.st.target.is_x64())).contains(n));
                if let (Some(n), Some(c)) = (n, self.const_int(opnds[1])) {
                    let byte = c as u8 as u64;
                    let mf = self.plain_mf(op);
                    let mut splat = None;
                    let scalar = self.slot_derived(a[0]);
                    for (o, t) in mem_chunks(n as u64, !scalar && self.vec128) {
                        let v = if t.is_vector() {
                            *splat.get_or_insert_with(|| {
                                let b = self.b.ins().iconst(clt::I8, byte as i64);
                                self.b.ins().splat(t, b)
                            })
                        } else {
                            let pat = byte.wrapping_mul(0x0101_0101_0101_0101)
                                & (u64::MAX >> (64 - t.bits()));
                            self.b.ins().iconst(t, pat as i64)
                        };
                        self.b.ins().store(mf, v, a[0], o);
                    }
                    return;
                }
                let memop_done = if crate::pgo::memop_on()
                    && !self.st.volatile.contains(op)
                    && self.b.func.dfg.value_type(a[2]) == clt::I64
                    && let Some(c) = self.const_int(opnds[1])
                    && let Some(&(hot_sz, _)) = self.st.memop_hints.get(op)
                    && hot_sz <= 128
                {
                    Some(self.emit_memop_set_fast(op, a[0], c as u8 as u64, a[2], hot_sz))
                } else {
                    None
                };
                let cfg = self.tcfg;
                self.b.call_memset(cfg, a[0], a[1], a[2]);
                if let Some(done) = memop_done {
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(done);
                }
                return;
            }
            "llvm.trap" => {
                self.b.ins().trap(TrapCode::unwrap_user(3));
                self.terminated = true;
                return;
            }
            "llvm.ctpop" => self.b.ins().popcnt(a[0]),
            "llvm.ctlz" => self.b.ins().clz(a[0]),
            // `ctlz_nonzero`: the count is below the bit width, recorded
            // as a value range (`pliron_clif_opt::vfacts`) so `63 - clz`
            // (`NonZero::ilog2`) folds to `clz ^ 63`.
            "llvm.ctlz_nz" => {
                let r = self.b.ins().clz(a[0]);
                if *VFACTS_RANGE {
                    let ty = self.b.func.dfg.value_type(r);
                    if ty.is_int() && ty.bits() <= 64 {
                        self.vfacts.range.insert(r, (ty.bits(), 0, ty.bits() as u64 - 1));
                    }
                }
                r
            }
            "llvm.cttz" => self.b.ins().ctz(a[0]),
            "llvm.cttz_nz" => {
                let ty = self.b.func.dfg.value_type(a[0]);
                let r = if self.m.isa().triple().architecture == target_lexicon::Architecture::X86_64
                    && ty.bits() <= 64
                {
                    self.b.ins().ctz_nonzero(a[0])
                } else {
                    self.b.ins().ctz(a[0])
                };
                if *VFACTS_RANGE {
                    let rt = self.b.func.dfg.value_type(r);
                    if rt.is_int() && rt.bits() <= 64 {
                        self.vfacts.range.insert(r, (rt.bits(), 0, rt.bits() as u64 - 1));
                    }
                }
                r
            }
            "llvm.bswap" => {
                if self.b.func.dfg.value_type(a[0]) == clt::I8 {
                    a[0]
                } else {
                    self.b.ins().bswap(a[0])
                }
            }
            "llvm.bitreverse" => self.b.ins().bitrev(a[0]),
            "llvm.fshl" | "llvm.fshr" => {
                let t = self.b.func.dfg.value_type(a[0]);
                let w = t.bits() as i64;
                let s = self.b.ins().band_imm_u(a[2], w - 1);
                if a[0] == a[1] {
                    if name == "llvm.fshl" {
                        self.b.ins().rotl(a[0], s)
                    } else {
                        self.b.ins().rotr(a[0], s)
                    }
                } else {
                    let wv = self.b.ins().iconst(t, w);
                    let inv = self.b.ins().isub(wv, s);
                    let (hi, lo) = if name == "llvm.fshl" {
                        (self.b.ins().ishl(a[0], s), self.b.ins().ushr(a[1], inv))
                    } else {
                        (self.b.ins().ishl(a[0], inv), self.b.ins().ushr(a[1], s))
                    };
                    let comb = self.b.ins().bor(hi, lo);
                    let z = self.b.ins().icmp_imm_s(IntCC::Equal, s, 0);
                    let keep = if name == "llvm.fshl" { a[0] } else { a[1] };
                    self.b.ins().select(z, keep, comb)
                }
            }
            n if n.ends_with(".with.overflow") => {
                let t = self.b.func.dfg.value_type(a[0]);
                let (r, of) = match (n, t == clt::I128) {
                    ("llvm.smul.with.overflow" | "llvm.umul.with.overflow", true) => {
                        let slot = self.slot(4, 4);
                        let f = if n.starts_with("llvm.s") {
                            "__rust_i128_mulo"
                        } else {
                            "__rust_u128_mulo"
                        };
                        let r = self.libcall(
                            f,
                            &[t, t, self.tcfg.pointer_type()],
                            &[t],
                            &[a[0], a[1], slot],
                        )[0];
                        let o = self
                            .b
                            .ins()
                            .load(clt::I32, MemFlagsData::trusted(), slot, 0);
                        (r, self.b.ins().icmp_imm_s(IntCC::NotEqual, o, 0))
                    }
                    ("llvm.sadd.with.overflow", _) => self.b.ins().sadd_overflow(a[0], a[1]),
                    ("llvm.uadd.with.overflow", _) => self.b.ins().uadd_overflow(a[0], a[1]),
                    ("llvm.ssub.with.overflow", _) => self.b.ins().ssub_overflow(a[0], a[1]),
                    ("llvm.usub.with.overflow", _) => self.b.ins().usub_overflow(a[0], a[1]),
                    ("llvm.smul.with.overflow", _) => self.b.ins().smul_overflow(a[0], a[1]),
                    ("llvm.umul.with.overflow", _) => self.b.ins().umul_overflow(a[0], a[1]),
                    _ => panic!("unknown intrinsic {n}"),
                };
                self.set(op, smallvec![r, of]);
                return;
            }
            "llvm.uadd.sat" | "llvm.usub.sat" | "llvm.sadd.sat" | "llvm.ssub.sat" => {
                let (x, y) = (a[0], a[1]);
                let t = self.b.func.dfg.value_type(x);
                if t.is_vector() {
                    let ins = self.b.ins();
                    match name {
                        "llvm.uadd.sat" => ins.uadd_sat(x, y),
                        "llvm.usub.sat" => ins.usub_sat(x, y),
                        "llvm.sadd.sat" => ins.sadd_sat(x, y),
                        _ => ins.ssub_sat(x, y),
                    }
                } else {
                    let (r, of) = match name {
                        "llvm.uadd.sat" => self.b.ins().uadd_overflow(x, y),
                        "llvm.usub.sat" => self.b.ins().usub_overflow(x, y),
                        "llvm.sadd.sat" => self.b.ins().sadd_overflow(x, y),
                        _ => self.b.ins().ssub_overflow(x, y),
                    };
                    let zero = self.b.ins().iconst(t, 0);
                    let ones = self.b.ins().bnot(zero);
                    let sat = match name {
                        "llvm.uadd.sat" => ones,
                        "llvm.usub.sat" => zero,
                        _ => {
                            // x < 0 saturates to MIN (= !MAX), else to MAX.
                            let max = self.b.ins().ushr_imm_u(ones, 1);
                            let sign = self.b.ins().sshr_imm_u(x, t.bits() as i64 - 1);
                            self.b.ins().bxor(sign, max)
                        }
                    };
                    self.b.ins().select(of, sat, r)
                }
            }
            "llvm.fptoui.sat" | "llvm.fptosi.sat" => {
                let t = self.ty_leaves(self.res_ty(op))[0].1;
                self.fcvt_sat(name == "llvm.fptosi.sat", t, a[0])
            }
            n if n.starts_with("pliron.v") => {
                let rt = self.ty_leaves(self.res_ty(op))[0].1;
                self.vec_op(n, &a, rt)
            }
            "llvm.fabs" => {
                let t = self.b.func.dfg.value_type(a[0]);
                if t == clt::F16 || t == clt::F128 {
                    self.fabs_wide(a[0])
                } else {
                    self.b.ins().fabs(a[0])
                }
            }
            "llvm.copysign" => {
                let t = self.b.func.dfg.value_type(a[0]);
                if t == clt::F16 || t == clt::F128 {
                    self.fcopysign_wide(a[0], a[1])
                } else {
                    self.b.ins().fcopysign(a[0], a[1])
                }
            }
            n @ ("llvm.sqrt" | "llvm.floor" | "llvm.ceil" | "llvm.trunc" | "llvm.roundeven"
            | "llvm.fma" | "llvm.fmuladd" | "llvm.minimum" | "llvm.maximum") => {
                let t = self.b.func.dfg.value_type(a[0]);
                let h = t == clt::F16
                    && (!self.fn_has_fp16
                        || matches!(
                            n,
                            "llvm.floor" | "llvm.ceil" | "llvm.trunc" | "llvm.roundeven"
                        ));
                let a: Vec<_> = if h {
                    // f16 widens to f32: exact for these (sqrt/rounding are
                    // innocuous under double rounding at 11 -> 24 bits).
                    a.iter().map(|&x| self.h2f(x)).collect()
                } else {
                    a.to_vec()
                };
                let r = if t == clt::F128 {
                    // No Cranelift lowering; compiler-builtins' libm port
                    // exports e.g. fmaf128.
                    let base = match n {
                        "llvm.sqrt" => "sqrt",
                        "llvm.floor" => "floor",
                        "llvm.ceil" => "ceil",
                        "llvm.trunc" => "trunc",
                        "llvm.roundeven" => "roundeven",
                        "llvm.minimum" => "fminimum",
                        "llvm.maximum" => "fmaximum",
                        _ => "fma",
                    };
                    let f = format!("{base}f128");
                    let ps = vec![t; a.len()];
                    self.libcall(&f, &ps, &[t], &a)[0]
                } else {
                    match n {
                        "llvm.sqrt" => self.b.ins().sqrt(a[0]),
                        "llvm.floor" => self.b.ins().floor(a[0]),
                        "llvm.ceil" => self.b.ins().ceil(a[0]),
                        "llvm.trunc" => self.b.ins().trunc(a[0]),
                        "llvm.roundeven" => self.b.ins().nearest(a[0]),
                        "llvm.minimum" => self.b.ins().fmin(a[0], a[1]),
                        "llvm.maximum" => self.b.ins().fmax(a[0], a[1]),
                        "llvm.fmuladd"
                            if !self.fn_has_fma && crate::env_is("PLIRON_FMULADD_SPLIT", "1") =>
                        {
                            let p = self.b.ins().fmul(a[0], a[1]);
                            self.b.ins().fadd(p, a[2])
                        }
                        _ => self.b.ins().fma(a[0], a[1], a[2]),
                    }
                };
                if h { self.f2h(r) } else { r }
            }
            n if matches!(
                n,
                "llvm.round"
                    | "llvm.sin"
                    | "llvm.cos"
                    | "llvm.exp"
                    | "llvm.exp2"
                    | "llvm.log"
                    | "llvm.log2"
                    | "llvm.log10"
                    | "llvm.pow"
                    | "llvm.tan"
                    | "llvm.sinh"
                    | "llvm.cosh"
                    | "llvm.tanh"
                    | "llvm.asin"
                    | "llvm.acos"
                    | "llvm.atan"
                    | "llvm.atan2"
                    | "llvm.minnum"
                    | "llvm.maxnum"
                    | "llvm.minimumnum"
                    | "llvm.maximumnum"
            ) =>
            {
                // No Cranelift instruction: call libm, like cg_llvm does on x86.
                let t = self.b.func.dfg.value_type(a[0]);
                if fminmax_on()
                    && matches!(
                        n,
                        "llvm.minnum" | "llvm.maxnum" | "llvm.minimumnum" | "llvm.maximumnum"
                    )
                {
                    let is_max = matches!(n, "llvm.maxnum" | "llvm.maximumnum");
                    let quiet = matches!(n, "llvm.minimumnum" | "llvm.maximumnum");
                    if t == clt::F16 {
                        let (x, y) = (self.h2f(a[0]), self.h2f(a[1]));
                        let m = self.fminmax_num(is_max, quiet, x, y);
                        let r = self.f2h(m);
                        return self.set1(op, r);
                    }
                    if matches!(t.lane_type(), clt::F32 | clt::F64) {
                        let r = self.fminmax_num(is_max, quiet, a[0], a[1]);
                        return self.set1(op, r);
                    }
                }
                let base = match &n["llvm.".len()..] {
                    "minnum" | "minimumnum" => "fmin",
                    "maxnum" | "maximumnum" => "fmax",
                    b => b,
                };
                if t == clt::F16 && n != "llvm.round" {
                    // No f16 libm on most hosts: widen, call the f32 form, narrow.
                    let w: Vec<_> = a.iter().map(|&x| self.h2f(x)).collect();
                    let ps = vec![clt::F32; w.len()];
                    let m = self.libcall(&format!("{base}f"), &ps, &[clt::F32], &w)[0];
                    let r = self.f2h(m);
                    return self.set1(op, r);
                }
                let f = match t {
                    clt::F32 => format!("{base}f"),
                    clt::F64 => base.to_string(),
                    clt::F16 | clt::F128 if n == "llvm.round" => {
                        format!("{base}f{}", if t == clt::F16 { "16" } else { "128" })
                    }
                    _ => panic!("pliron->cranelift: unsupported intrinsic {n} on {t}"),
                };
                let ps = vec![t; a.len()];
                self.libcall(&f, &ps, &[t], &a)[0]
            }
            "llvm.ldexp" => {
                let t = self.b.func.dfg.value_type(a[0]);
                let et = self.b.func.dfg.value_type(a[1]);
                let exp = if et == clt::I32 {
                    a[1]
                } else if et.bits() < 32 {
                    self.b.ins().sextend(clt::I32, a[1])
                } else {
                    let lo = self.b.ins().iconst(et, i32::MIN as i64);
                    let hi = self.b.ins().iconst(et, i32::MAX as i64);
                    let c = self.b.ins().smax(a[1], lo);
                    let c = self.b.ins().smin(c, hi);
                    self.b.ins().ireduce(clt::I32, c)
                };
                if t == clt::F16 {
                    let x = self.h2f(a[0]);
                    let m = self.libcall("ldexpf", &[clt::F32, clt::I32], &[clt::F32], &[x, exp])[0];
                    let r = self.f2h(m);
                    return self.set1(op, r);
                }
                let f = match t {
                    clt::F32 => "ldexpf",
                    clt::F64 => "ldexp",
                    _ => panic!("pliron->cranelift: unsupported intrinsic llvm.ldexp on {t}"),
                };
                self.libcall(f, &[t, clt::I32], &[t], &[a[0], exp])[0]
            }
            "llvm.abs" => {
                let x = self.get1(opnds[0]);
                self.b.ins().iabs(x)
            }
            // `PLIRON_A64_FRINTA` (`src/intrinsic.rs`, aarch64 only): C
            // `round` as one `frinta`.
            "pliron.a64.frinta" => {
                let x = self.get1(opnds[0]);
                self.b.ins().a64_frinta(x)
            }
            // `PLIRON_WASM_ROUND` (`src/intrinsic.rs`, wasm32 only): exact
            // IEEE-754 ties-away-from-zero `round` as
            // `trunc(x + copysign(nextDown(0.5), x))`.
            "pliron.wasm.round" => {
                let x = self.get1(opnds[0]);
                let t = self.b.func.dfg.value_type(x);
                let h = if t == clt::F32 {
                    self.b.ins().f32const(Ieee32::with_bits(0x3eff_ffff))
                } else {
                    self.b
                        .ins()
                        .f64const(Ieee64::with_bits(0x3fdf_ffff_ffff_ffff))
                };
                let s = self.b.ins().fcopysign(h, x);
                let a = self.b.ins().fadd(x, s);
                self.b.ins().trunc(a)
            }
            "llvm.umax" | "llvm.umin" | "llvm.smax" | "llvm.smin" => {
                let (x, y) = (self.get1(opnds[0]), self.get1(opnds[1]));
                match name {
                    "llvm.umax" => self.b.ins().umax(x, y),
                    "llvm.umin" => self.b.ins().umin(x, y),
                    "llvm.smax" => self.b.ins().smax(x, y),
                    _ => self.b.ins().smin(x, y),
                }
            }
            "pliron.eh.rethrow" if self.seh() => {
                let pt = self.tcfg.pointer_type();
                let tls = self.eh_tls();
                let exn = self.b.ins().load(pt, MemFlagsData::new(), tls, 8);
                let z = self.iconst_any(pt, 0);
                self.set1(op, z);
                self.seh_rethrow(exn);
                return;
            }
            "pliron.eh.rethrow" if self.eh_data.is_some() => {
                // Emulated rethrow (`cleanup_ret` with no unwind dest):
                // the exception pointer is still in `__pliron_eh`; set the
                // flag again and keep unwinding by early-return.
                let pt = self.tcfg.pointer_type();
                let z = self.iconst_any(pt, 0);
                self.set1(op, z);
                self.eh_raise();
                return;
            }
            n => panic!("pliron->cranelift: unsupported intrinsic {n}"),
        };
        self.set1(op, r);
    }
}

/// Blocks that lie on a CFG cycle (successor edges only): those that can
/// reach themselves. Quadratic; functions over 4,000 blocks get nothing.
/// The largest power of two, or small constant factor, a CLIF integer is
/// known to be a multiple of (`n = len * size_of::<T>()`): 1 when nothing
/// is known. Reporting only (`pliron::memfast` census).
fn clif_stride(dfg: &ir::DataFlowGraph, v: ir::Value, depth: u32) -> u64 {
    use cranelift_codegen::ir::{InstructionData, Opcode};
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let Some(inst) = dfg.value_def(v).inst() else {
        return 1;
    };
    let rec = |x: ir::Value| if depth == 0 { 1 } else { clif_stride(dfg, x, depth - 1) };
    let cap = |x: u64| x.clamp(1, 1 << 20);
    match dfg.insts[inst] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
            // A divisor of the constant: itself when small, else its
            // power-of-two part (an `iadd x, -24` must not claim more).
            let c = (imm.bits() as i64).unsigned_abs();
            if c == 0 {
                1 << 20
            } else if c <= 1 << 20 {
                c
            } else {
                1 << c.trailing_zeros().min(20)
            }
        }
        InstructionData::Binary { opcode, args } => match opcode {
            Opcode::Imul => cap(rec(args[0]).saturating_mul(rec(args[1]))),
            Opcode::Iadd | Opcode::Isub => gcd(rec(args[0]), rec(args[1])),
            // `x & mask`: a multiple of the mask's low zero bits.
            Opcode::Band => {
                let tz = |x: ir::Value| match dfg.value_def(x).inst().map(|i| &dfg.insts[i]) {
                    Some(InstructionData::UnaryImm { opcode: Opcode::Iconst, imm }) => {
                        Some(1u64 << (imm.bits() as u64).trailing_zeros().min(20))
                    }
                    _ => None,
                };
                match (tz(args[0]), tz(args[1])) {
                    (_, Some(m)) => m.max(1 << rec(args[0]).trailing_zeros().min(20)),
                    (Some(m), _) => m.max(1 << rec(args[1]).trailing_zeros().min(20)),
                    _ => 1,
                }
            }
            Opcode::Ishl => match dfg.value_def(args[1]).inst().map(|i| &dfg.insts[i]) {
                Some(InstructionData::UnaryImm { opcode: Opcode::Iconst, imm }) => {
                    cap(rec(args[0]).saturating_mul(1u64 << ((imm.bits() as u64) & 63).min(20)))
                }
                _ => 1,
            },
            _ => 1,
        },
        InstructionData::Unary { opcode: Opcode::Uextend | Opcode::Sextend, arg } => rec(arg),
        InstructionData::Ternary { opcode: Opcode::Select, args } => gcd(rec(args[1]), rec(args[2])),
        _ => 1,
    }
}

fn cycle_blocks(ctx: &Context, pblocks: &[Ptr<BasicBlock>]) -> rustc_hash::FxHashSet<Ptr<BasicBlock>> {
    let mut out = rustc_hash::FxHashSet::default();
    let n = pblocks.len();
    if n > 4000 {
        return out;
    }
    let idx: FxHashMap<Ptr<BasicBlock>, usize> = pblocks.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let succ: Vec<Vec<usize>> = pblocks
        .iter()
        .map(|b| match b.deref(ctx).iter(ctx).last() {
            Some(t) => t.deref(ctx).successors(ctx).filter_map(|d| idx.get(&d).copied()).collect(),
            None => Vec::new(),
        })
        .collect();
    let cyc = cycle_flags(&succ);
    for i in 0..n {
        if cyc[i] {
            out.insert(pblocks[i]);
        }
    }
    out
}

/// The blocks of region `r`, and every block their ops' successors name
/// (transitively), that reach themselves over one or more edges, every
/// op's successor list counted: the answer `reaches(s, b)` for some
/// successor `s` of `b` gives, for all `b` at once.
fn all_cycle_blocks(ctx: &Context, r: Ptr<pliron::region::Region>) -> FxHashSet<Ptr<BasicBlock>> {
    let mut bs: Vec<Ptr<BasicBlock>> = r.deref(ctx).collect_vec(ctx);
    let mut idx: FxHashMap<Ptr<BasicBlock>, usize> =
        bs.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let mut succ: Vec<Vec<usize>> = Vec::with_capacity(bs.len());
    let mut i = 0;
    while i < bs.len() {
        let mut v = Vec::new();
        for op in bs[i].deref(ctx).iter(ctx) {
            for d in op.deref(ctx).successors(ctx) {
                let j = *idx.entry(d).or_insert_with(|| {
                    bs.push(d);
                    bs.len() - 1
                });
                v.push(j);
            }
        }
        succ.push(v);
        i += 1;
    }
    let cyc = cycle_flags(&succ);
    bs.iter().zip(cyc).filter(|(_, c)| *c).map(|(&b, _)| b).collect()
}

/// `cyc[i]`: block `i` reaches itself over one or more `succ` edges.
/// A block does exactly when its strongly connected component has
/// another block or it has an edge to itself: one iterative Tarjan pass
/// instead of a search from every block, which was quadratic (half of
/// `FnLower::lower`'s own time on polars_core).
fn cycle_flags(succ: &[Vec<usize>]) -> Vec<bool> {
    let n = succ.len();
    const UNSEEN: u32 = u32::MAX;
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0u32; n];
    let mut on = vec![false; n];
    let mut cyc = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    // (block, next successor to visit)
    let mut call: Vec<(usize, usize)> = Vec::new();
    let mut next = 0u32;
    for r in 0..n {
        if index[r] != UNSEEN {
            continue;
        }
        index[r] = next;
        low[r] = next;
        next += 1;
        stack.push(r);
        on[r] = true;
        call.push((r, 0));
        while let Some(&(v, k)) = call.last() {
            if let Some(&w) = succ[v].get(k) {
                call.last_mut().unwrap().1 = k + 1;
                if index[w] == UNSEEN {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    call.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            call.pop();
            if let Some(&(u, _)) = call.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == index[v] {
                let start = stack.iter().rposition(|&x| x == v).unwrap();
                let many = stack.len() - start > 1;
                for &x in &stack[start..] {
                    on[x] = false;
                    cyc[x] = many || succ[x].contains(&x);
                }
                stack.truncate(start);
            }
        }
    }
    cyc
}

#[cfg(test)]
mod cycle_flags_tests {
    use super::cycle_flags;

    /// The search `cycle_blocks` did before: from each block's
    /// successors, look for the block itself.
    fn reference(succ: &[Vec<usize>]) -> Vec<bool> {
        let n = succ.len();
        let mut seen = vec![usize::MAX; n];
        let mut out = vec![false; n];
        let mut stack = Vec::new();
        for i in 0..n {
            stack.clear();
            stack.extend(succ[i].iter().copied());
            while let Some(x) = stack.pop() {
                if x == i {
                    out[i] = true;
                    break;
                }
                if seen[x] == i {
                    continue;
                }
                seen[x] = i;
                stack.extend(succ[x].iter().copied());
            }
        }
        out
    }

    #[test]
    fn matches_the_per_block_search_on_random_graphs() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        for _ in 0..4000 {
            let n = 1 + rnd(40) as usize;
            let dens = 1 + rnd(4);
            let succ: Vec<Vec<usize>> = (0..n)
                .map(|_| (0..rnd(dens + 1)).map(|_| rnd(n as u64) as usize).collect())
                .collect();
            assert_eq!(cycle_flags(&succ), reference(&succ), "{succ:?}");
        }
    }
}

/// `lt_loop_blocks`' default: distinct restarted variables that make a
/// call-free loop worth the zeros. Below about the allocatable integer
/// registers (28 on aarch64) the carried values sit in registers anyway;
/// `tokenize`'s loop restarts 18, `sum_postcard`'s serde decode loop 58
/// (docs/history/2026-10-31-tokenize.md).
const LT_PRESSURE: usize = 24;

/// Where `PLIRON_LTUNDEF`'s zeros pay: blocks of a CFG cycle (successor
/// edges plus invoke landing pads; strongly connected components by an
/// iterative Tarjan walk) that holds a call, or whose lifetime markers
/// restart at least `PLIRON_LTUNDEF_PRESSURE` distinct promoted variables.
fn lt_loop_blocks(
    ctx: &Context,
    st: &State,
    pblocks: &[Ptr<BasicBlock>],
    vars: &FxHashMap<Value, Vec<(cranelift_frontend::Variable, ClType)>>,
) -> rustc_hash::FxHashSet<Ptr<BasicBlock>> {
    let pressure: usize = crate::env_get("PLIRON_LTUNDEF_PRESSURE")
        .and_then(|v| v.parse().ok())
        .unwrap_or(LT_PRESSURE);
    // Distinct variables each block's markers restart.
    let restarts = |b: Ptr<BasicBlock>, out: &mut FxHashSet<usize>| {
        for op in b.deref(ctx).iter(ctx) {
            if !st
                .intrinsics
                .get(op)
                .is_some_and(|n| matches!(n.as_str(), "llvm.lifetime.start" | "llvm.lifetime.end"))
            {
                continue;
            }
            let p = op.deref(ctx).get_operand(ctx, 1);
            let slices = st.lt_slices.get(p).map(|v| v.as_slice()).unwrap_or(&[]);
            for a in std::iter::once(&p).chain(slices) {
                if let Some(vs) = vars.get(a) {
                    for &(v, _) in vs {
                        out.insert(v.index());
                    }
                }
            }
        }
    };
    let idx: FxHashMap<Ptr<BasicBlock>, usize> =
        pblocks.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let n = pblocks.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut call = vec![false; n];
    for (i, &b) in pblocks.iter().enumerate() {
        for op in b.deref(ctx).iter(ctx) {
            if Operation::is_op::<CallOp>(op, ctx) {
                call[i] = true;
                if let Some(&(pad, _)) = st.invokes.get(op)
                    && let Some(&j) = idx.get(&pad)
                {
                    succ[i].push(j);
                }
            }
        }
        if let Some(t) = b.deref(ctx).iter(ctx).last() {
            succ[i].extend(t.deref(ctx).successors(ctx).filter_map(|d| idx.get(&d).copied()));
        }
    }
    let mut out = rustc_hash::FxHashSet::default();
    const UNSEEN: usize = usize::MAX;
    let (mut index, mut low) = (vec![UNSEEN; n], vec![0usize; n]);
    let mut on = vec![false; n];
    let (mut stack, mut next) = (Vec::new(), 0usize);
    for root in 0..n {
        if index[root] != UNSEEN {
            continue;
        }
        let mut dfs = vec![(root, 0usize)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&mut (v, ref mut k)) = dfs.last_mut() {
            if let Some(&w) = succ[v].get(*k) {
                *k += 1;
                if index[w] == UNSEEN {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    dfs.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            dfs.pop();
            if let Some(&(u, _)) = dfs.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == index[v] {
                let at = stack.iter().rposition(|&x| x == v).unwrap();
                let scc = stack.split_off(at);
                for &x in &scc {
                    on[x] = false;
                }
                // A cycle: more than one block, or a self-edge.
                let cyclic = scc.len() > 1 || succ[v].contains(&v);
                let hot = cyclic
                    && (scc.iter().any(|&x| call[x]) || {
                        let mut vs = FxHashSet::default();
                        for &x in &scc {
                            restarts(pblocks[x], &mut vs);
                        }
                        vs.len() >= pressure
                    });
                if hot {
                    out.extend(scc.iter().map(|&x| pblocks[x]));
                }
            }
        }
    }
    out
}

/// Reverse postorder from the entry block, then any unreachable blocks, so
/// every SSA definition is lowered before its uses.
/// Blocks that end in `unreachable`, call a `#[cold]` function, are the
/// unlikely side of an expect branch, or only lead to such blocks.
fn cold_blocks(
    ctx: &Context,
    st: &State,
    pblocks: &[Ptr<BasicBlock>],
) -> rustc_hash::FxHashSet<Ptr<BasicBlock>> {
    let mut cold = rustc_hash::FxHashSet::default();
    // The block's last op, off the list's tail (a walk of the whole list
    // per call before: once per block per sweep).
    let term = |b: Ptr<BasicBlock>| b.deref(ctx).get_tail().unwrap();
    // `PLIRON_PGO_COLDFN=1` (opt-in): count-0 blocks are cold-marked only
    // when the function itself ran in the profile (nonzero entry count).
    // A count-0 block in a function the profile never saw is no
    // information, not coldness evidence — marking the whole body cold
    // deoptimizes code that can run hot in production (tokenize +23%
    // exact instructions under a hashmap+hmget-only profile;
    // target/pginline-report.md).
    let fn_ran = !pliron_cfg::env_is("PLIRON_PGO_COLDFN", "1")
        || crate::pgo::block_count(st, pblocks[0]).is_some_and(|c| c > 0);
    let pgo_cold = !pliron_cfg::env_is("PLIRON_PGO_COLD", "0");
    for &b in pblocks {
        let hit = b.deref(ctx).iter(ctx).any(|op| {
            Operation::is_op::<UnreachableOp>(op, ctx)
                || crate::inline::direct_callee(ctx, st, op)
                    .is_some_and(|s| st.funcs.get(s).is_some_and(|f| f.cold))
        }) || (pgo_cold
            && fn_ran
            && crate::pgo::block_count(st, b).is_some_and(|c| c == 0));
        if hit {
            cold.insert(b);
        }
        let t = term(b);
        if let Some(&e) = st.expect.get(t) {
            let s = t.deref(ctx).get_successor(ctx, if e { 1 } else { 0 });
            // An expect hint that marks a loop arm cold (hashbrown's
            // `likely(match_empty)` marks the probe-advance latch
            // "unlikely") banishes a back-edge that runs once per
            // iteration — as hot as the loop itself. Skip the mark when
            // `s` can reach `b` back: the edge is part of a cycle.
            if !reaches(ctx, s, b) {
                cold.insert(s);
            }
        }
    }
    // A block other than the entry turns cold once every entry of its
    // successor list is cold: the least fixpoint, which the sweep below
    // reaches in rounds over all blocks. With every successor one of
    // `pblocks`, a worklist over predecessor lists reaches it in one pass.
    let n = pblocks.len();
    let idx: FxHashMap<Ptr<BasicBlock>, usize> =
        pblocks.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut closed = true;
    'scan: for i in 1..n {
        for d in term(pblocks[i]).deref(ctx).successors(ctx) {
            match idx.get(&d) {
                Some(&j) => succ[i].push(j),
                None => {
                    closed = false;
                    break 'scan;
                }
            }
        }
    }
    if closed {
        let mut is_cold: Vec<bool> = pblocks.iter().map(|b| cold.contains(b)).collect();
        let mut pstart = vec![0usize; n + 1];
        for s in &succ {
            for &j in s {
                pstart[j + 1] += 1;
            }
        }
        for j in 0..n {
            pstart[j + 1] += pstart[j];
        }
        let mut fill = pstart.clone();
        let mut pred = vec![0usize; pstart[n]];
        // `rem[i]`: entries of block i's successor list not cold yet.
        let mut rem = vec![0usize; n];
        for (i, s) in succ.iter().enumerate() {
            for &j in s {
                pred[fill[j]] = i;
                fill[j] += 1;
                if !is_cold[j] {
                    rem[i] += 1;
                }
            }
        }
        // Only a block that turns cold from here is pushed: one cold
        // already was never counted in `rem`.
        let mut work: Vec<usize> = Vec::new();
        for i in 1..n {
            if !is_cold[i] && !succ[i].is_empty() && rem[i] == 0 {
                is_cold[i] = true;
                cold.insert(pblocks[i]);
                work.push(i);
            }
        }
        while let Some(j) = work.pop() {
            for &i in &pred[pstart[j]..pstart[j + 1]] {
                if is_cold[i] {
                    continue;
                }
                rem[i] -= 1;
                if rem[i] == 0 {
                    is_cold[i] = true;
                    cold.insert(pblocks[i]);
                    work.push(i);
                }
            }
        }
    } else {
        loop {
            let mut changed = false;
            for &b in &pblocks[1..] {
                if cold.contains(&b) {
                    continue;
                }
                let t = term(b);
                let succ: Vec<_> = t.deref(ctx).successors(ctx).collect();
                if !succ.is_empty() && succ.iter().all(|s| cold.contains(s)) {
                    cold.insert(b);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    cold.remove(&pblocks[0]);
    cold
}

/// Can `from` reach `to` through terminator successors? Used to keep
/// expect-hinted cold marks off cycle edges.
fn reaches(ctx: &Context, from: Ptr<BasicBlock>, to: Ptr<BasicBlock>) -> bool {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut stack = vec![from];
    while let Some(b) = stack.pop() {
        if b == to {
            return true;
        }
        if !seen.insert(b) {
            continue;
        }
        for op in b.deref(ctx).iter(ctx) {
            stack.extend(op.deref(ctx).successors(ctx));
        }
    }
    false
}

pub fn rpo(ctx: &Context, st: &State, blocks: &[Ptr<BasicBlock>]) -> Vec<Ptr<BasicBlock>> {
    rpo_split(ctx, st, blocks).0
}

/// Reverse post-order of the reachable blocks, then the unreachable ones;
/// also returns how many are reachable.
fn rpo_split(
    ctx: &Context,
    st: &State,
    blocks: &[Ptr<BasicBlock>],
) -> (Vec<Ptr<BasicBlock>>, usize) {
    // Invoke landing pads count as successors so values defined before an
    // invoke are lowered before the landing-pad code that uses them.
    // Per op in block order: its successors, then its landing pad. Only
    // the terminator has successors (as `domcheck::succs` relies on), so
    // the ops ahead of it are walked only when the block may hold an
    // invoke (`Invokes::may_be_in`), for their pads.
    let succs = |b: Ptr<BasicBlock>| -> Vec<Ptr<BasicBlock>> {
        let bb = b.deref(ctx);
        let tail = pliron::linked_list::ContainsLinkedList::get_tail(&*bb);
        let mut out = Vec::new();
        if st.invokes.may_be_in(ctx, b) {
            for op in bb.iter(ctx) {
                if Some(op) == tail {
                    break;
                }
                debug_assert_eq!(op.deref(ctx).get_num_successors(), 0);
                out.extend(st.invokes.get(op).map(|&(l, _)| l));
            }
        }
        if let Some(op) = tail {
            let mut v: Vec<_> = op.deref(ctx).successors(ctx).collect();
            // Profile-weighted order: hottest successor first, so RPO
            // places hot blocks earlier in the function's layout.
            if let Some(cs) = st.prof_edges.get(op) {
                let mut ord: Vec<usize> = (0..v.len()).collect();
                ord.sort_by_key(|&i| std::cmp::Reverse(cs.get(i).copied().unwrap_or(0)));
                v = ord.into_iter().map(|i| v[i]).collect();
            }
            out.extend(v);
            out.extend(st.invokes.get(op).map(|&(l, _)| l));
        }
        out
    };
    let mut seen = rustc_hash::FxHashSet::default();
    let mut post = Vec::new();
    let mut stack = vec![(blocks[0], succs(blocks[0]), 0usize)];
    seen.insert(blocks[0]);
    while let Some((b, ss, i)) = stack.last_mut() {
        if let Some(&n) = ss.get(*i) {
            *i += 1;
            if seen.insert(n) {
                let ns = succs(n);
                stack.push((n, ns, 0));
            }
        } else {
            post.push(*b);
            stack.pop();
        }
    }
    post.reverse();
    let n = post.len();
    post.extend(blocks.iter().copied().filter(|b| !seen.contains(b)));
    (post, n)
}

/// Constant-size mem{cpy,move,set} up to this many bytes are expanded inline
/// (unaligned scalar loads/stores) instead of calling libc.
/// Constant-size memcpy/memmove/memset up to this many bytes are expanded inline.
const SMALL_MEM: i128 = 128;

/// The constant-size inline-expansion cap: `PLIRON_SMALLMEM` when set,
/// `SMALL_MEM` otherwise. LLVM inlines constant copies up to 256 bytes on
/// aarch64 (its smallest memcpy calls in the syn corpus are 264 bytes;
/// 256 = eight `ldp q`/`stp q` pairs), and the COPYPAIR_VEC/COPYPAIR2
/// regrouping gives the expansion the same pair shape. Native only: on
/// wasm the copy the call path emits is a single `memory.copy` bulk-memory
/// instruction — what LLVM emits there even for a 136-byte constant copy —
/// with no call overhead to beat, so inlining is pure size cost.
fn small_mem_cap(wasm: bool, x64: bool) -> i128 {
    if wasm {
        return SMALL_MEM;
    }
    // 2026-12-03: target-dependent inline-copy cap (exact callgrind evidence,
    // target/smallmem-x64-report.md + smallmem-report.md). aarch64 256 =
    // LLVM-aarch64's own inline/call boundary exactly (313 syn call sites
    // -> 0, per-size-identical counts). x64 160: LLVM-x64-linux inlines to
    // 128, but inlining wins speed at every size measured (-42..-64%, even
    // under adversarial xmm pressure — glibc's memcpy dispatch cost grows
    // with size); 160 captures the dense rustc-node cluster 136-160 (84%
    // of the band population) at a population/vector boundary, while
    // 193-256 costs the worst per-site bytes. `PLIRON_SMALLMEM=<n>` overrides.
    crate::env_get("PLIRON_SMALLMEM")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if x64 { 160 } else { 256 })
}

fn mem_chunks(n: u64, wide_ok: bool) -> Vec<(i32, ClType)> {
    let mut v = Vec::new();
    let mut o = 0;
    let wide = if wide_ok && crate::pass_enabled("PLIRON_SIMD") {
        16
    } else {
        0
    };
    for (sz, t) in [
        (wide, clt::I8X16),
        (8, clt::I64),
        (4, clt::I32),
        (2, clt::I16),
        (1, clt::I8),
    ] {
        if sz == 0 {
            continue;
        }
        while n - o >= sz {
            v.push((o as i32, t));
            o += sz;
        }
    }
    v
}

/// `UnsignedDivisionByConstantInfo` for u128 (Hacker's Delight ch. 10,
/// `magicu`): returns `(magic, post_shift, is_add)` where
/// `x / d == mulhi128(x, magic) >> post_shift` for all `x < 2^128`, or with
/// `is_add`, `q = (mulhi128(x, magic) + ((x - mulhi128(x, magic)) >> 1))`
/// then `>> post_shift`. All arithmetic wraps mod 2^128 like a W-bit APInt.
/// Fold width for `rem_u128_fold`: the largest `w ≤ 62` with
/// `2^w ≡ 1 (mod d)` — a multiple of `ord_d(2)` that leaves ≥ 32 bits per
/// limb so the limb sum always fits u64. `None` when the order exceeds 62
/// (e.g. `u64::MAX`-scale divisors), which falls back to magic multiply.
fn fold_width(d: u128) -> Option<u32> {
    debug_assert!(d > 1 && d % 2 == 1);
    let mut p = 1u128;
    for ord in 1..=62u32 {
        // `2p mod d` without the `2p` overflow when `d > 2^127`.
        p = if p >= d - p { p - (d - p) } else { p + p };
        if p == 1 {
            return Some(ord * (62 / ord));
        }
    }
    None
}

/// `d⁻¹ mod 2^128` for odd `d` via Newton iteration — `inv = d` is exact
/// to 3 bits and each step doubles them (3→6→12→24→48→96→192).
fn modinv_u128(d: u128) -> u128 {
    debug_assert!(d % 2 == 1);
    let mut inv = d;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u128.wrapping_sub(d.wrapping_mul(inv)));
    }
    debug_assert_eq!(d.wrapping_mul(inv), 1);
    inv
}

fn magicu128(d: u128) -> (u128, u32, bool) {
    debug_assert!(d > 1);
    let all_ones = u128::MAX;
    let signed_min = 1u128 << 127;
    let signed_max = signed_min - 1;
    // NC: largest dividend with NC % d == d - 1.
    let nc = all_ones - all_ones.wrapping_add(1).wrapping_sub(d) % d;
    let mut p = 127u32;
    let (mut q1, mut r1) = (signed_min / nc, signed_min % nc);
    let (mut q2, mut r2) = (signed_max / d, signed_max % d);
    let mut add = false;
    loop {
        p += 1;
        if r1 >= nc - r1 {
            q1 = (q1 << 1) | 1;
            r1 = (r1 << 1).wrapping_sub(nc);
        } else {
            q1 <<= 1;
            r1 <<= 1;
        }
        if r2 + 1 >= d - r2 {
            add |= q2 >= signed_max;
            q2 = (q2 << 1) | 1;
            r2 = (r2 << 1).wrapping_add(1).wrapping_sub(d);
        } else {
            add |= q2 >= signed_min;
            q2 <<= 1;
            r2 = (r2 << 1).wrapping_add(1);
        }
        let delta = d - 1 - r2;
        if !(p < 256 && (q1 < delta || (q1 == delta && r1 == 0))) {
            break;
        }
    }
    (q2.wrapping_add(1), p - 128 - u32::from(add), add)
}


/// PGO: give blocks the CLIF passes created a profile count where the
/// CFG leaves no doubt (`PLIRON_PROF_INFER=0` disables). About half the
/// blocks reach the backend without one — preheaders, rotated guards,
/// unrolled copies, cold adapters, split edges — and block placement
/// then falls back to static guesses around them. Rules, to a fixpoint
/// (4 sweeps): a block marked cold never ran; a block between a
/// single-successor predecessor and it alone (or a single-predecessor
/// successor and it alone) ran as often as that neighbour; a block all
/// of whose predecessors only jump to it ran as often as they did
/// together; the other arm of a two-way branch whose first arm is known
/// and private ran the remainder.
fn prof_infer(func: &mut ir::Function) {
    if pliron_cfg::env_is("PLIRON_PROF_INFER", "0") {
        return;
    }
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(func);
    let blocks: Vec<ir::Block> = func.layout.blocks().collect();
    let npred = |b: ir::Block| cfg.pred_iter(b).count();
    let succs = |b: ir::Block| -> smallvec::SmallVec<[ir::Block; 4]> {
        let mut v: smallvec::SmallVec<[ir::Block; 4]> = cfg.succ_iter(b).collect();
        v.sort();
        v.dedup();
        v
    };
    for _ in 0..4 {
        let mut changed = false;
        for &b in &blocks {
            if func.layout.prof_count(b).is_some() {
                continue;
            }
            let known = |x: ir::Block| func.layout.prof_count(x);
            let ss = succs(b);
            let preds: smallvec::SmallVec<[ir::Block; 4]> = cfg.pred_iter(b).map(|p| p.block).collect();
            let c = if func.layout.is_cold(b) {
                Some(0)
            } else if let [p] = preds[..]
                && succs(p).len() == 1
                && let Some(c) = known(p)
            {
                Some(c)
            } else if let [s] = ss[..]
                && npred(s) == 1
                && let Some(c) = known(s)
            {
                Some(c)
            } else if !preds.is_empty() && preds.iter().all(|&p| succs(p).len() == 1 && known(p).is_some()) {
                Some(preds.iter().map(|&p| known(p).unwrap()).fold(0u64, u64::saturating_add))
            } else if let [p] = preds[..]
                && let Some(cp) = known(p)
                && let [x, y] = succs(p)[..]
                && let other = if x == b { y } else { x }
                && npred(other) == 1
                && let Some(co) = known(other)
            {
                Some(cp.saturating_sub(co))
            } else {
                None
            };
            if let Some(c) = c {
                func.layout.set_prof_count(b, c);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}
