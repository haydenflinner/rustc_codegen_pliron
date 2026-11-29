//! `PLIRON_XCGU_SHARE` (default off): cross-CGU construction sharing for
//! xcgu copies. 60% of copy construction volume is the 2nd+ instance of
//! the same symbol across CGUs, and construction is deterministic — so a
//! shared symbol's body is built once into a crate-wide template context
//! and every CGU's copy (including the first one's) is replicated out of
//! it by `xclone`'s cross-context body copy, which re-interns types and
//! attributes into the destination context. Replication skips the MIR
//! walk, layout queries and builder churn entirely; in-context clone cost
//! measures ~40% of construction.
//!
//! Correctness shape: replication must reproduce, in the destination CGU,
//! exactly what fresh construction would have written — the body IR, the
//! `State` side-table entries keyed by its ops/values, and the ordered
//! side effects on the identifier counter (`State::ident` mints — the
//! counter also names `__rcg_alloc.N` symbols, which reach object bytes).
//! Bodies whose construction is CGU-state-dependent in ways sharing can't
//! replay (constant-carrying private globals, data-symbol constants,
//! inline asm, debug locations, unhandled attr/type kinds) are excluded by
//! the shareability scan and take the fresh-construction path instead.
//!
//! The template `CodegenCx` lives for the whole crate compile; modgen is
//! serial and single-threaded, so all access is uncontended.

use std::sync::Mutex;

use pliron::identifier::Identifier;
use pliron_ir_opt::state::ConstVal;

use rustc_hash::FxHashMap;
use rustc_middle::ty::{Instance, TyCtxt};

use crate::builder::Builder;
use pliron_ir_opt::state::State;
use pliron::op::Op;
use pliron::r#type::Typed;
use rustc_codegen_ssa::mono_item::MonoItemExt;
use crate::context::CodegenCx;

struct Templates<'tcx> {
    cx: CodegenCx<'tcx>,
    /// sym -> shareable; absent = not yet built.
    shareable: FxHashMap<String, bool>,
    /// sym -> the destination-independent body analysis, computed once on
    /// the first replication (None = replication impossible, fall back to
    /// fresh construction forever). Everything in `BodyAnalysis` is a
    /// fact about the template body alone: all replication failure modes
    /// (type/attr kind coverage, debug locations, nested regions, operands
    /// reaching in from outside the body) are kind- or shape-based, never
    /// dependent on the destination context's state, so one verdict
    /// serves every CGU.
    analysis: FxHashMap<String, Option<BodyAnalysis>>,
}

/// Destination-independent facts of one template body, computed in a
/// single walk on the first replication and reused by every later one.
struct BodyAnalysis {
    /// Callee syms in body first-use order (call callees, then
    /// symbol-valued constants, per op in block order) — the order fresh
    /// construction's lazy `get_fn` imports declare them in.
    decl_order: Vec<String>,
    /// External constant operands in first-use order, transitive through
    /// `ConstVal::Agg`: (template value, template type). Each is an
    /// unlinked `undef` shell in the template; replication re-creates the
    /// shells in the destination.
    shells: Vec<(pliron::value::Value, pliron::r#type::TypeHandle)>,
}

// One crate per rustc process (same assumption as xcgu's MonoTable) and
// modgen is serial, so the lock is never contended and the lifetime erase
// matches `xcgu::mono_table`'s.
fn with_templates<'tcx, R>(tcx: TyCtxt<'tcx>, f: impl FnOnce(&mut Templates<'tcx>) -> R) -> R {
    static T: std::sync::OnceLock<Mutex<usize>> = std::sync::OnceLock::new();
    // The box is leaked for the life of the crate compile; the pointer is
    // stashed in the usize. Contents are !Sync (RefCell), but only the
    // serial modgen thread ever locks this.
    let m = T.get_or_init(|| {
        let cx = CodegenCx::new(tcx, "xcgu_tmpl", None);
        // The template accumulates every shared body crate-wide; without a
        // reservation the arena doubling copies the full contents at every
        // growth step (the construction memmove hotspot, but crate-scale).
        // Virtual memory only where untouched. Estimate: distinct copied
        // symbols x their average constructed size.
        if tcx.sess.opts.optimize != rustc_session::config::OptLevel::No {
            let ndistinct = copy_lists(tcx).replication.len();
            cx.pctx.borrow_mut().reserve_ir(ndistinct * 100 + 4096);
        }
        let t = Templates {
            cx: unsafe { std::mem::transmute::<CodegenCx<'_>, CodegenCx<'static>>(cx) },
            shareable: FxHashMap::default(),
            analysis: FxHashMap::default(),
        };
        Mutex::new(Box::into_raw(Box::new(t)) as usize)
    });
    let guard = m.lock().unwrap();
    let t = unsafe { &mut *(*guard as *mut Templates<'tcx>) };
    f(t)
}

pub fn share_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::env_is("PLIRON_XCGU_SHARE", "1"))
}

/// Every CGU's copy list, computed once per crate (the analysis is
/// deterministic; modgen uses the same cache so the per-CGU fixpoint runs
/// exactly once either way).
struct CopyLists {
    /// Per-CGU copy lists in partition order.
    lists: Vec<Vec<Instance<'static>>>,
    /// sym -> number of CGUs copying it.
    replication: FxHashMap<String, usize>,
}

fn copy_lists<'tcx>(tcx: TyCtxt<'tcx>) -> &'static CopyLists {
    static L: std::sync::OnceLock<CopyLists> = std::sync::OnceLock::new();
    L.get_or_init(|| {
        let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
        let mut replication = FxHashMap::default();
        let mut lists = Vec::new();
        for cgu in parts.iter() {
            let list: Vec<Instance> = crate::xcgu::copies(tcx, cgu);
            for &inst in &list {
                *replication.entry(tcx.symbol_name(inst).name.to_string()).or_insert(0) += 1;
            }
            let list: Vec<Instance<'static>> = unsafe { std::mem::transmute(list) };
            lists.push(list);
        }
        CopyLists { lists, replication }
    })
}

/// The copy list `module_codegen` should use for `cgu` — the shared
/// precomputation when sharing is on (identical vector either way), the
/// direct call otherwise.
pub fn copies<'tcx>(tcx: TyCtxt<'tcx>, cgu: &rustc_middle::mono::CodegenUnit<'tcx>) -> Vec<Instance<'tcx>> {
    if !share_on() {
        return crate::xcgu::copies(tcx, cgu);
    }
    let parts = tcx.collect_and_partition_mono_items(()).codegen_units;
    let idx = parts
        .iter()
        .position(|c| c.name() == cgu.name())
        .expect("cgu not in partition");
    let l = copy_lists(tcx);
    unsafe { std::mem::transmute::<Vec<Instance<'static>>, Vec<Instance<'tcx>>>(l.lists[idx].clone()) }
}

fn replication_count(tcx: TyCtxt<'_>, sym: &str) -> usize {
    copy_lists(tcx).replication.get(sym).copied().unwrap_or(0)
}

/// Build the template body for `inst` (once per crate) and assess whether
/// replication can reproduce it. Returns shareable.
pub static TMPL_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Fallback reasons: 0 replication<2, 1 unshareable-at-build, 2 analysis-negative, 3 clone-failed.
pub static FRESH_WHY: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];
pub static TMPL_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FRESH_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn build_template<'tcx>(tcx: TyCtxt<'tcx>, inst: Instance<'tcx>, sym: &str) -> bool {
    with_templates(tcx, |t| {
        if let Some(&s) = t.shareable.get(sym) {
            return s;
        }
        let timing = crate::env_get("PLIRON_MODGEN_FILE").is_some();
        let t0 = if timing { crate::thread_cpu_ms() } else { 0.0 };
        let r = build_template_inner(tcx, t, inst, sym);
        if timing {
            use std::sync::atomic::Ordering::Relaxed;
            TMPL_US.fetch_add(((crate::thread_cpu_ms() - t0) * 1e3) as u64, Relaxed);
            TMPL_N.fetch_add(1, Relaxed);
        }
        r
    })
}

fn build_template_inner<'tcx>(_tcx: TyCtxt<'tcx>, t: &mut Templates<'tcx>, inst: Instance<'tcx>, sym: &str) -> bool {
    {
        if let Some(&s) = t.shareable.get(sym) {
            return s;
        }
        let cx = &mut t.cx;
        // Mirror what module_codegen does for a copy: predefine Internal,
        // then define.
        rustc_middle::mono::MonoItem::Fn(inst).predefine::<Builder<'_, '_>>(
            cx,
            "xcgu_tmpl",
            rustc_attr_ir::Linkage::Internal,
            rustc_middle::mono::Visibility::Default,
        );
        let data = rustc_middle::mono::MonoItemData {
            inlined: true,
            linkage: rustc_attr_ir::Linkage::Internal,
            visibility: rustc_middle::mono::Visibility::Default,
            size_estimate: 0,
        };
        let globals_before = cx.st.borrow().globals.len();
        let asm_before = cx.st.borrow().asm.len();
        rustc_middle::mono::MonoItem::Fn(inst).define::<Builder<'_, '_>>(cx, "xcgu_tmpl", data);
        let shareable = analyze(cx, sym, globals_before, asm_before);
        t.shareable.insert(sym.to_string(), shareable);
        if !shareable {
            tracing::info!(target: "pliron::stats", "xcgu-share: {sym} unshareable");
        }
        shareable
    }
}

/// Construction is shareable unless it is CGU-state-dependent in a way
/// replication cannot replay:
/// - it created globals or asm text (private constant globals, vtable
///   creations, inline asm) — their counter names / contents are effects
///   we don't reproduce;
/// - any constant references a data symbol rather than a function;
/// - anything `xclone` can't remap (caught at replicate time by the
///   memoized dry pass — see `replicate`).
fn analyze(cx: &CodegenCx<'_>, sym: &str, globals_before: usize, asm_before: usize) -> bool {
    {
        let st = cx.st.borrow();
        if st.globals.len() != globals_before || st.asm.len() != asm_before {
            return false;
        }
    }
    let (st, ctx) = (cx.st.borrow(), cx.pctx.borrow());
    let Some(f) = st.funcs.get(sym) else { return false };
    for b in pliron_ir_opt::inline::blocks(&ctx, f.op) {
        for op in pliron_ir_opt::inline::ops(&ctx, b) {
            let vs: Vec<Value> = {
                let or = op.deref(&ctx);
                or.operands(&ctx).chain(or.results(&ctx)).collect()
            };
            for v in vs {
                if !const_shareable(&st, v) {
                    return false;
                }
            }
        }
        let args: Vec<Value> = b.deref(&ctx).arguments(&ctx).collect();
        for v in args {
            if !const_shareable(&st, v) {
                return false;
            }
        }
    }
    true
}

/// A constant-bearing value is replication-safe if its payload doesn't
/// reference a data symbol: function symbols resolve in every copying CGU
/// by coverability; data symbols may not exist in the destination the way
/// the template created them (their creation is also what the
/// globals/asm growth check in `analyze` excludes).
fn const_shareable(st: &State, v: Value) -> bool {
    match st.consts.get(v) {
        Some(ConstVal::Sym { sym, .. }) => st.funcs.contains_key(sym),
        _ => true,
    }
}

use pliron::value::Value;

/// `inst` is about to be defined as a local copy in `cx` (its decl exists
/// from predefine). When sharing applies, build-or-reuse the template and
/// replicate the body into `cx`, returning true — the caller skips the
/// fresh `define`. False means: construct fresh as today.
pub fn maybe_define<'tcx>(tcx: TyCtxt<'tcx>, cx: &mut CodegenCx<'tcx>, inst: Instance<'tcx>) -> bool {
    if !share_on() {
        return false;
    }
    use std::sync::atomic::Ordering::Relaxed;
    let r = maybe_define_inner(tcx, cx, inst);
    if !r {
        FRESH_N.fetch_add(1, Relaxed);
    }
    r
}

fn maybe_define_inner<'tcx>(tcx: TyCtxt<'tcx>, cx: &mut CodegenCx<'tcx>, inst: Instance<'tcx>) -> bool {
    let sym = tcx.symbol_name(inst).name;
    use std::sync::atomic::Ordering::Relaxed;
    let minrep: usize = crate::env_get("PLIRON_XCGU_SHARE_MINREP")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    if replication_count(tcx, sym) < minrep {
        FRESH_WHY[0].fetch_add(1, Relaxed);
        return false;
    }
    if !build_template(tcx, inst, sym) {
        FRESH_WHY[1].fetch_add(1, Relaxed);
        return false;
    }
    let r = replicate(tcx, cx, sym);
    if !r {
        // analysis-negative and clone-failed are counted inside replicate;
        // this arm only tags the clone-failed remainder (3 - already-bumped
        // analysis count is reconciled in the report: analysis failures
        // return before the clone, so both never fire for one instance).
        FRESH_WHY[3].fetch_add(1, Relaxed);
    }
    r
}

/// One walk over the template body collecting everything replication
/// needs: the defs, the external-constant shells (transitively through
/// `ConstVal::Agg`) and the callee declaration order. Returns None when
/// the body is not a closed copy — an operand reaching in from outside
/// that is not a constant `undef` shell. Pure template facts: the result
/// is cached per symbol and reused by every replication.
fn analyze_body(cx: &CodegenCx<'_>, src_op: pliron::context::Ptr<pliron::operation::Operation>) -> Option<BodyAnalysis> {
    let src = cx.pctx.borrow();
    let st = cx.st.borrow();
    let mut decl_order: Vec<String> = Vec::new();
    let mut decl_seen = rustc_hash::FxHashSet::default();
    let mut worklist: Vec<Value> = Vec::new();
    let mut seen = rustc_hash::FxHashSet::default();
    let mut defs = rustc_hash::FxHashSet::default();
    for b in pliron_ir_opt::inline::blocks(&src, src_op) {
        for a in b.deref(&src).arguments(&src) {
            defs.insert(a);
        }
        for op in pliron_ir_opt::inline::ops(&src, b) {
            for v in op.deref(&src).results(&src) {
                defs.insert(v);
            }
            if let Some(ci) = st.calls.get(op) {
                if let Some(cs) = &ci.callee {
                    if decl_seen.insert(cs.clone()) {
                        decl_order.push(cs.clone());
                    }
                }
            }
            for v in op.deref(&src).operands(&src) {
                if let Some(ConstVal::Sym { sym: cs, .. }) = st.consts.get(v) {
                    if decl_seen.insert(cs.clone()) {
                        decl_order.push(cs.clone());
                    }
                }
                if seen.insert(v) {
                    worklist.push(v);
                }
            }
        }
    }
    let mut shells: Vec<(Value, pliron::r#type::TypeHandle)> = Vec::new();
    let mut wi = 0;
    while wi < worklist.len() {
        let v = worklist[wi];
        wi += 1;
        if defs.contains(&v) {
            continue;
        }
        let cv = st.consts.get(v)?;
        if let ConstVal::Agg(vs) = cv {
            for &u in vs {
                if seen.insert(u) {
                    worklist.push(u);
                }
            }
        }
        let def = v.defining_op()?;
        if !pliron::operation::Operation::is_op::<pliron_llvm::ops::UndefOp>(def, &src) {
            return None;
        }
        shells.push((v, v.get_type(&src)));
    }
    Some(BodyAnalysis { decl_order, shells })
}

/// Replicate the template body of `sym` into `cx`'s predeclared copy.
/// Shares nothing mutable: the clone is a full independent copy.
///
/// Cost shape: the first replication of a symbol pays the one-time
/// analysis walk plus the xclone failure check (run template→template:
/// interning the same content back into the same context is a no-op, so
/// it exercises exactly the clone's kind coverage without touching any
/// destination); every replication — including the first — then costs
/// the shell/decl replay (proportional to the body's external constants
/// and callees, not its size), ONE clone walk and the `mirror_state`
/// table copy. No per-replication snapshots of the template's
/// identifier/func tables (that was the O(n²): the tables grow with
/// every template built, the replication count is in the thousands).
/// Measurement-only cumulative replication phase times (microseconds,
/// thread-cpu): analysis, shells, decls, clone, mirror, plus replication
/// count. Emitted on the `PLIRON_MODGEN_FILE` rows; zero-cost-ish clock
/// reads only happen when that measurement knob is set.
pub static SHARE_US: [std::sync::atomic::AtomicU64; 6] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

pub fn share_timing_row() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "share n {} an {:.3} sh {:.3} de {:.3} cl {:.3} mi {:.3} tmpln {} tmpl {:.3} freshn {}",
        SHARE_US[5].load(Relaxed),
        SHARE_US[0].load(Relaxed) as f64 / 1e3,
        SHARE_US[1].load(Relaxed) as f64 / 1e3,
        SHARE_US[2].load(Relaxed) as f64 / 1e3,
        SHARE_US[3].load(Relaxed) as f64 / 1e3,
        SHARE_US[4].load(Relaxed) as f64 / 1e3,
        TMPL_N.load(Relaxed),
        TMPL_US.load(Relaxed) as f64 / 1e3,
        FRESH_N.load(Relaxed),
    ) + &format!(
        " why1 {} why2 {} why3 {}",
        FRESH_WHY[0].load(Relaxed),
        FRESH_WHY[1].load(Relaxed) + FRESH_WHY[2].load(Relaxed),
        FRESH_WHY[3].load(Relaxed),
    )
}

fn replicate<'tcx>(tcx: TyCtxt<'tcx>, cx: &mut CodegenCx<'tcx>, sym: &str) -> bool {
    let timing = crate::env_get("PLIRON_MODGEN_FILE").is_some();
    let mut marks = [0.0f64; 5];
    let mut last = if timing { crate::thread_cpu_ms() } else { 0.0 };
    macro_rules! mark {
        ($i:expr) => {
            if timing {
                let now = crate::thread_cpu_ms();
                marks[$i] = now - last;
                last = now;
            }
        };
    }
    let r = with_templates(tcx, |t| {
        // Everything downstream is interior-mutability through RefCells;
        // a shared reference is enough and dodges the closure capture
        // conflict (remap_ident needs the template state AND cx while the
        // clone holds borrows of both contexts).
        let cx: &CodegenCx<'tcx> = &*cx;
        let src_op = {
            let st = t.cx.st.borrow();
            let Some(f) = st.funcs.get(sym) else { return false };
            f.op
        };
        let Some(dst_op) = cx.st.borrow().funcs.get(sym).map(|f| f.op) else {
            return false;
        };
        // One-time analysis + failure check, cached per symbol.
        if !t.analysis.contains_key(sym) {
            // Measurement-only reason tally (PLIRON_MODGEN_FILE): which
            // coverage gap keeps this symbol from replicating.
            let mut why: Option<&'static str> = None;
            let an = analyze_body(&t.cx, src_op)
                .ok_or_else(|| {
                    why = Some("not-closed");
                })
                .and_then(|a| {
                    let src = t.cx.pctx.borrow();
                    let mut verbatim = |id: &Identifier| id.clone();
                    let mut xc = pliron_ir_opt::xclone::XClone::new();
                    match pliron_ir_opt::xclone::prescan_func_body(&src, &src, src_op, &mut verbatim, &mut xc) {
                        Ok(()) => Ok(a),
                        Err(pliron_ir_opt::xclone::Unsupported(tag)) => {
                            why = Some(tag);
                            Err(())
                        }
                    }
                })
                .ok();
            if an.is_none() {
                if let Some(path) = crate::env_get("PLIRON_MODGEN_FILE") {
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                        let _ = writeln!(f, "sharefail {} {}", sym, why.unwrap_or("?"));
                    }
                }
            }
            t.analysis.insert(sym.to_string(), an);
        }
        let Some(Some(an)) = t.analysis.get(sym) else {
            use std::sync::atomic::Ordering::Relaxed;
            FRESH_WHY[2].fetch_add(1, Relaxed);
            return false;
        };
        mark!(0);
        // The type/attr interning memo is per-destination: reuse it across
        // all of this CGU's replications (most types/attrs are shared
        // across bodies — composite types in particular cost a recursive
        // remap walk per replication when the memo is cold).
        let mut memo = cx.xcmemo.borrow_mut();
        let xc = memo.get_or_insert_with(pliron_ir_opt::xclone::XClone::new);
        xc.reset_body();
        // Constants: clone the undef shells into the destination exactly
        // as construction created them (unlinked — invisible in the
        // module, so their creation order doesn't reach the output).
        {
            let src = t.cx.pctx.borrow();
            let mut shell_types = Vec::with_capacity(an.shells.len());
            for &(sv, sty) in &an.shells {
                let Ok(dty) = xc.remap_type(&src, &cx.pctx.borrow(), sty) else {
                    return false;
                };
                shell_types.push((sv, dty));
            }
            drop(src);
            let mut dst = cx.pctx.borrow_mut();
            for (sv, dty) in shell_types {
                let op = pliron_llvm::ops::UndefOp::new(&mut dst, dty).get_operation();
                let dv = op.deref(&dst).get_result(&dst, 0);
                xc.vmap.insert(sv, dv);
            }
        }
        mark!(1);
        // Callee declarations: replication re-declares every referenced
        // callee in the destination exactly as fresh construction's lazy
        // `get_fn` import would — the inliner resolves callee syms through
        // `st.funcs`, a missing declaration is a dangling reference (and a
        // panic in the inline pass). Declaration order follows the body's
        // first-use order — what fresh construction's lazy imports produce
        // — so the module's op sequence (and the identifier mints, which
        // `declare_fn_sym` performs) match. Func type/exts looked up on
        // demand in the template (no snapshot).
        {
            let src = t.cx.pctx.borrow();
            for cs in &an.decl_order {
                if cx.st.borrow().funcs.contains_key(cs.as_str()) {
                    continue;
                }
                let Some((fty, exts)) = t.cx.st.borrow().funcs.get(cs).map(|fi| (fi.ty, fi.exts.clone())) else {
                    continue;
                };
                let Ok(ty) = xc.remap_type(&src, &cx.pctx.borrow(), fty) else {
                    continue;
                };
                // Copy-construction callees import (`get_fn`); the linkage
                // a mono item or another copy carries arrives through
                // predefine, never through the copy body.
                cx.declare_fn_sym(cs, ty, cranelift_module::Linkage::Import, exts);
            }
        }
        mark!(2);
        // The clone proper. Callee identifiers resolve through the
        // destination's `ident()` — minted by the declarations above (or
        // predefine) in the exact sequence fresh construction produces.
        // The template's identifier->sym table is consulted on demand:
        // only direct-call callees ever reach this closure.
        let tcx_cx: &CodegenCx<'tcx> = &t.cx;
        let mut remap_ident = |id: &Identifier| -> Identifier {
            let s = id.to_string();
            let sym = tcx_cx.st.borrow().ident_to_sym.get(&s).cloned();
            match sym {
                Some(sym) => cx.ident(&sym),
                None => id.clone(),
            }
        };
        {
            let src = t.cx.pctx.borrow();
            let dst = &mut *cx.pctx.borrow_mut();
            if pliron_ir_opt::xclone::clone_func_body_into(&src, dst, src_op, dst_op, &mut remap_ident, xc)
                .is_err()
            {
                return false;
            }
        }
        mark!(3);
        mirror_state(&t.cx, cx, xc);
        mark!(4);
        true
    });
    if timing {
        use std::sync::atomic::Ordering::Relaxed;
        for (i, m) in marks.iter().enumerate() {
            SHARE_US[i].fetch_add((m * 1e3) as u64, Relaxed);
        }
        SHARE_US[5].fetch_add(1, Relaxed);
    }
    r
}

/// Mirror every construction-time `State` entry of the template body into
/// the destination, keyed by the cloned ops/values. Missing entries here
/// change what IR-opt/lowering sees — the byte-identical-rlib validation
/// is the backstop, keep this list in sync with what `builder.rs`/
/// `consts.rs`/`context.rs` write during body construction.
fn mirror_state(tcx_cx: &CodegenCx<'_>, cx: &CodegenCx<'_>, xc: &mut pliron_ir_opt::xclone::XClone) {
    let tst = tcx_cx.st.borrow();
    let mut dst = cx.st.borrow_mut();
    let call_entries: Vec<(pliron::context::Ptr<pliron::operation::Operation>, pliron_ir_opt::state::CallInfo)> = xc
        .omap
        .iter()
        .filter_map(|(&sop, &dop)| tst.calls.get(sop).map(|ci| (dop, ci.clone())))
        .collect();
    for (dop, mut ci) in call_entries {
        // fn_ty is a type handle — it need not occur anywhere in the body
        // (it lives only in this table), so remap it on the spot.
        ci.fn_ty = {
            let src = tcx_cx.pctx.borrow();
            let dctx = cx.pctx.borrow();
            match xc.remap_type(&src, &dctx, ci.fn_ty) {
                Ok(t) => t,
                // The remap cannot fail here: prescan interned every type
                // constructor the body uses, and call types are built from
                // the same constructors. A miss would be a copier bug;
                // keep the entry out entirely rather than smuggle a
                // foreign handle.
                Err(_) => continue,
            }
        };
        dst.calls.insert(dop, ci);
    }
    for (&sop, &dop) in &xc.omap {
        if let Some(name) = tst.intrinsics.get(sop) {
            dst.intrinsics.insert(dop, name.clone());
        }
        if let Some(k) = tst.rmw.get(sop) {
            dst.rmw.insert(dop, k.clone());
        }
        if tst.volatile.contains(sop) {
            dst.volatile.insert(dop);
        }
        if tst.nonnull.contains(sop) {
            dst.nonnull.insert(dop);
        }
        if tst.inbounds.contains(sop) {
            dst.inbounds.insert(dop);
        }
        if let Some(&(catch, b)) = tst.invokes.get(sop) {
            let nc = *xc.bmap.get(&catch).unwrap_or(&catch);
            dst.invokes.insert(dop, (nc, b));
        }
        if let Some(&x) = tst.ne_null.get(sop) {
            if let Some(&nx) = xc.vmap.get(&x) {
                dst.ne_null.insert(dop, nx);
            }
        }
        if let Some(&x) = tst.eq_null.get(sop) {
            if let Some(&nx) = xc.vmap.get(&x) {
                dst.eq_null.insert(dop, nx);
            }
        }
    }
    for (&sv, &dv) in &xc.vmap {
        if let Some(cv) = tst.consts.get(sv) {
            let cv = match cv {
                ConstVal::Agg(vs) => ConstVal::Agg(
                    vs.iter()
                        .map(|v| xc.vmap.get(v).copied().unwrap_or(*v))
                        .collect(),
                ),
                other => other.clone(),
            };
            dst.consts.insert(dv, cv);
        }
        if let Some(&a) = tst.allocas.get(sv) {
            dst.allocas.insert(dv, a);
        }
    }
}


