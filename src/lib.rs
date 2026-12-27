//! rustc codegen backend: rustc_codegen_ssa -> pliron LLVM dialect -> Cranelift -> object.
//! No LLVM is linked; pliron-llvm is built without its `llvm-sys` features.

#![feature(rustc_private)]
#![allow(clippy::too_many_arguments)]

extern crate rustc_abi;
extern crate rustc_apfloat;
extern crate rustc_ast;
extern crate rustc_attr_ir;
extern crate rustc_codegen_ssa;
extern crate rustc_const_eval;
extern crate rustc_data_structures;
#[cfg(not(target_family = "wasm"))]
extern crate rustc_driver;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_metadata;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_structures;
extern crate rustc_symbol_mangling;
extern crate rustc_target;
extern crate rustc_type_ir;

mod abi;
mod asm;
mod hot_layout;
mod builder;
mod cgucache;
mod cgupool;
mod debuginfo;
mod devirt;
mod field_order;
mod consts;
mod context;
mod intrinsic;
mod lto;
mod lto_ir;
mod simd;
mod repart;
mod target;
mod type_of;
mod types;
mod wasm;
mod xcgu;
mod xdedup;
mod xcgu_share;
mod xcrate;

// CLIF-pass modules live in the stable-Rust `pliron-clif-opt` crate; the
// glob re-export keeps `crate::<pass>` paths working unchanged.
pub use pliron_clif_lower::{eh, hot, lower, obj_sym, objmerge};
pub use pliron_clif_opt::*;
pub use pliron_ir_opt::{
    address_taken, callgvn, constload, domcheck, guardelim, h2s, has_body, inline, instcombine, lutcorr,
    memcpyopt, nnret, nocapture, nounwind, nowrite, pgo, phisimp, ptrfwd, retarg, sccp, spec, sroa, willreturn,
    xoridem,
};

use std::any::Any;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_module::Linkage;
use rustc_ast::expand::allocator::{
    AllocatorMethod, AllocatorTy, NO_ALLOC_SHIM_IS_UNSTABLE, default_fn_name, global_fn_name,
};
use rustc_codegen_ssa::back::lto::ThinModule;
use rustc_codegen_ssa::back::write::{
    CodegenContext, EmitObj, FatLtoInput, ModuleConfig, SharedEmitter, TargetMachineFactoryFn,
    ThinLtoInput,
};
use rustc_codegen_ssa::base::{codegen_crate, maybe_create_entry_wrapper};
use rustc_codegen_ssa::mono_item::MonoItemExt;
use rustc_codegen_ssa::traits::*;
use rustc_codegen_ssa::{CompiledModule, CompiledModules, CrateInfo, ModuleCodegen, TargetConfig};
use rustc_data_structures::profiling::SelfProfilerRef;
use rustc_middle::dep_graph::IncrCompSession;
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_session::config::OptLevel;
use rustc_session::output::OutputType;
use rustc_span::Symbol;
use rustc_symbol_mangling::mangle_internal_symbol;

pub use builder::Builder;
pub use context::CodegenCx;
use context::Exts;

#[derive(Clone)]
pub struct PlironCodegenBackend;

pub struct PlironModule {
    pub obj: Vec<u8>,
    pub ir: String,
    pub asm: String,
    /// Postcard-encoded pre-iropt pliron IR for real cross-crate fat LTO.
    pub lto_ir: Option<Vec<u8>>,
    /// `Some` while this module's finish work is queued in `cgupool`;
    /// `optimize` resolves it into `obj`/`ir`/`asm` on a worker thread.
    pub pending: Option<u32>,
}

impl PlironModule {
    /// A module finished inline.
    fn of(f: cgupool::Finished) -> Self {
        PlironModule { obj: f.obj, ir: f.ir, asm: f.asm, lto_ir: f.lto_ir, pending: None }
    }
}

pub struct PlironBuffer(Vec<u8>);

/// `serialize_module` of a module whose stage B `cgupool` holds
/// (`PLIRON_XFACTS_ALL`): this prefix, then the pool key (LE u32).
const PENDING_MAGIC: &[u8] = b"pliron-held\0";

fn pending_key(data: &[u8]) -> Option<u32> {
    let k = data.strip_prefix(PENDING_MAGIC)?;
    Some(u32::from_le_bytes(k.try_into().ok()?))
}

impl ModuleBufferMethods for PlironBuffer {
    fn data(&self) -> &[u8] {
        &self.0
    }
}

/// `base_has_feature` for the codegen `Session` (its twin takes
/// `EarlySession`), plus `-Ctarget-feature` `+/-` overrides on top.
fn sess_has_feature(sess: &Session, feature: &str) -> bool {
    let baseline: &[&str] = match sess.target.arch {
        rustc_target::spec::Arch::X86_64 => &["fxsr", "sse", "sse2", "x87"],
        rustc_target::spec::Arch::AArch64 => &["neon"],
        _ => &[],
    };
    let cpu = sess
        .opts
        .cg
        .target_cpu
        .as_deref()
        .unwrap_or(&sess.target.cpu);
    let mut on = baseline.contains(&feature)
        || if cpu == "native" {
            native_feat(sess, feature)
        } else {
            cpu_features(cpu).contains(&feature)
        };
    for t in sess.opts.cg.target_feature.split(',') {
        let t = t.trim();
        if t == feature || t == format!("+{feature}") {
            on = true;
        } else if t == format!("-{feature}") {
            on = false;
        }
    }
    on
}
#[cfg(target_arch = "x86_64")]
fn native_feat(sess: &Session, feature: &str) -> bool {
    let _ = sess;
    match feature {
        "sse3" => std::arch::is_x86_feature_detected!("sse3"),
        "ssse3" => std::arch::is_x86_feature_detected!("ssse3"),
        "sse4.1" => std::arch::is_x86_feature_detected!("sse4.1"),
        "sse4.2" => std::arch::is_x86_feature_detected!("sse4.2"),
        "pclmulqdq" => std::arch::is_x86_feature_detected!("pclmulqdq"),
        "sha" => std::arch::is_x86_feature_detected!("sha"),
        "avx" => std::arch::is_x86_feature_detected!("avx"),
        "avx2" => std::arch::is_x86_feature_detected!("avx2"),
        "fma" => std::arch::is_x86_feature_detected!("fma"),
        "popcnt" => std::arch::is_x86_feature_detected!("popcnt"),
        "bmi1" => std::arch::is_x86_feature_detected!("bmi1"),
        "bmi2" => std::arch::is_x86_feature_detected!("bmi2"),
        "lzcnt" => std::arch::is_x86_feature_detected!("lzcnt"),
        "cmpxchg16b" => std::arch::is_x86_feature_detected!("cmpxchg16b"),
        "avx512f" => std::arch::is_x86_feature_detected!("avx512f"),
        "avx512dq" => std::arch::is_x86_feature_detected!("avx512dq"),
        "avx512vl" => std::arch::is_x86_feature_detected!("avx512vl"),
        "avx512bw" => std::arch::is_x86_feature_detected!("avx512bw"),
        "avx512cd" => std::arch::is_x86_feature_detected!("avx512cd"),
        "avx512vbmi" => std::arch::is_x86_feature_detected!("avx512vbmi"),
        "avx512bitalg" => std::arch::is_x86_feature_detected!("avx512bitalg"),
        "avx512vnni" => std::arch::is_x86_feature_detected!("avx512vnni"),
        "avxvnni" => std::arch::is_x86_feature_detected!("avxvnni"),
        _ => false,
    }
}
#[cfg(not(target_arch = "x86_64"))]
fn native_feat(_sess: &Session, _feature: &str) -> bool {
    false
}
// r[impl front.target.isa]
// r[impl front.target.settings]
// r[impl front.target.fp]
// r[impl native.obj.pic-tls]
// r[impl native.obj.fp]
pub(crate) fn build_isa(sess: &Session, tail_calls: bool, emit_eh: bool) -> Arc<dyn TargetIsa> {
    let mut fb = settings::builder();
    fb.set("unwind_info", if emit_eh { "true" } else { "false" })
        .unwrap();
    // COFF has no GOT: is_pic would emit sym@GOTPCREL loads that read the
    // symbol's bytes rather than its address.
    let coff = sess.target.options.binary_format == rustc_target::spec::BinaryFormat::Coff;
    fb.set("is_pic", if coff { "false" } else { "true" })
        .unwrap();
    if crate::env_is("PLIRON_RA_CHECK", "1") {
        fb.set("regalloc_checker", "true").unwrap();
    }
    fb.set(
        "enable_verifier",
        if cfg!(debug_assertions) {
            "true"
        } else {
            "false"
        },
    )
    .unwrap();
    // Frame pointers follow the target default and `-Cforce-frame-pointers`, as in
    // cg_clif: unwinding uses .eh_frame/.xdata, so rbp is free for the register
    // allocator. `PLIRON_OMIT_FP=0` keeps them unconditionally.
    let fp = { sess.target.options.frame_pointer }.ratchet(sess.opts.cg.force_frame_pointers);
    // Cranelift's x64 `return_call` emission requires frame pointers, and an
    // explicit `-Cforce-frame-pointers` wins outright. Otherwise omit fp even
    // where the spec defaults to `Always` (windows-msvc): unwind is
    // metadata-driven and LLVM drops it for ordinary functions the same way.
    let forced = sess.opts.cg.force_frame_pointers != rustc_target::spec::FramePointer::MayOmit;
    let keep_fp = tail_calls || forced || !pass_enabled("PLIRON_OMIT_FP");
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::lib", tracing::Level::DEBUG) {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::lib", "fp debug: spec={:?} cgflag={:?} ratchet={:?} tail_calls={} forced={} omit_fp={} keep={}",
                sess.target.options.frame_pointer,
                sess.opts.cg.force_frame_pointers,
                fp,
                tail_calls,
                forced,
                pass_enabled("PLIRON_OMIT_FP"),
                keep_fp
            )
        };
    }
    fb.set(
        "preserve_frame_pointers",
        if keep_fp { "true" } else { "false" },
    )
    .unwrap();
    let tls_model = match sess.target.options.binary_format {
        rustc_target::spec::BinaryFormat::Elf => "elf_gd",
        rustc_target::spec::BinaryFormat::MachO => "macho",
        rustc_target::spec::BinaryFormat::Coff => "coff",
        _ => "none",
    };
    // `-Ztls-model=initial-exec` (bootstrap passes it for rustc itself): no
    // `__tls_get_addr` call per access. `PLIRON_TLS_IE=0` keeps general-dynamic.
    // `PLIRON_TLS_IE_BIN` (default on, `=0` off) also enables `elf_ie` for
    // pure `Executable` crates on x86-64 ELF, matching LLVM's executable TLS
    // promotion without affecting `rlib`/`dylib`/`cdylib`.
    let bin_only_ie = pass_enabled("PLIRON_TLS_IE_BIN")
        && !sess.opts.crate_types.is_empty()
        && sess
            .opts
            .crate_types
            .iter()
            .all(|ct| *ct == rustc_structures::CrateType::Executable);
    let ie = sess.target.arch == rustc_target::spec::Arch::X86_64
        && sess.target.options.binary_format == rustc_target::spec::BinaryFormat::Elf
        && (matches!(
            sess.tls_model(),
            rustc_target::spec::TlsModel::InitialExec | rustc_target::spec::TlsModel::LocalExec
        ) || bin_only_ie)
        && pass_enabled("PLIRON_TLS_IE");
    // Vendored knobs measured on x86-64 (or native x86-64/AArch64) only.
    cranelift_codegen::pliron_set_x64_target(
        sess.target.arch == rustc_target::spec::Arch::X86_64,
    );
    cranelift_codegen::pliron_set_aarch64_target(
        sess.target.arch == rustc_target::spec::Arch::AArch64,
    );
    // `PLIRON_X64_CONSTRO=1` (opt-in): x86-64 ELF functions keep their
    // constants (vector masks, float bits) in `.rodata`, reached by
    // `PC32` relocations, instead of after their code in `.text`
    // (cranelift-object `pliron_const_relocs`). The instructions are the same.
    cranelift_codegen::pliron_set_consts_out(
        sess.target.arch == rustc_target::spec::Arch::X86_64
            && sess.target.options.binary_format == rustc_target::spec::BinaryFormat::Elf
            && env_is("PLIRON_X64_CONSTRO", "1"),
    );
    crate::lower::RET_NOEXT.store(
        sess.target.arch == rustc_target::spec::Arch::X86_64 && pass_enabled("PLIRON_RET_NOEXT"),
        std::sync::atomic::Ordering::Relaxed,
    );
    fb.set("tls_model", if ie { "elf_ie" } else { tls_model })
        .unwrap();
    fb.set("enable_llvm_abi_extensions", "true").unwrap();
    fb.enable("enable_multi_ret_implicit_sret").unwrap();
    // ISA extension flags from rustc's effective target features.
    // Without this everything compiles to the arch baseline (SSE2 on
    // x86-64) no matter what `-Ctarget-cpu`/`-Ctarget-feature` asks.
    for (feat, flag) in [
        ("sse3", "has_sse3"),
        ("ssse3", "has_ssse3"),
        ("sse4.1", "has_sse41"),
        ("sse4.2", "has_sse42"),
        ("pclmulqdq", "has_pclmulqdq"),
        ("sha", "has_sha"),
        ("popcnt", "has_popcnt"),
        ("avx", "has_avx"),
        ("avx2", "has_avx2"),
        ("fma", "has_fma"),
        ("bmi1", "has_bmi1"),
        ("bmi2", "has_bmi2"),
        ("lzcnt", "has_lzcnt"),
        ("cmpxchg16b", "has_cmpxchg16b"),
        ("avx512f", "has_avx512f"),
        ("avx512dq", "has_avx512dq"),
        ("avx512vl", "has_avx512vl"),
        ("avx512vbmi", "has_avx512vbmi"),
        ("avx512bitalg", "has_avx512bitalg"),
        ("avx512vnni", "has_avx512vnni"),
        ("avxvnni", "has_avx_vnni"),
    ] {
        if sess_has_feature(sess, feat) {
            let _ = fb.enable(flag);
        }
    }
    fb.set(
        "opt_level",
        if sess.opts.optimize == OptLevel::No || !crate::pass_enabled("PLIRON_COMPILE_EGRAPH") {
            "none"
        } else {
            "speed_and_size"
        },
    )
    .unwrap();
    if sess.opts.optimize == OptLevel::No && crate::pass_enabled("PLIRON_O0_FASTALLOC") {
        fb.set("regalloc_algorithm", "single_pass").unwrap();
    }
    // Inline stack probes keep large frames from jumping the guard page.
    // `inline` needs no `__cranelift_probestack` helper (only emitted on
    // x86_64/aarch64/riscv64 anyway).
    let triple = target_lexicon::Triple::from_str(&sess.target.llvm_target)
        .unwrap_or_else(|e| sess.dcx().fatal(format!("unsupported target: {e}")));
    if let target_lexicon::Architecture::Aarch64(_)
    | target_lexicon::Architecture::Riscv64(_)
    | target_lexicon::Architecture::X86_64 = triple.architecture
    {
        fb.enable("enable_probestack").unwrap();
        fb.set("probestack_strategy", "inline").unwrap();
    }
    let flags = settings::Flags::new(fb);
    let mut isa = cranelift_codegen::isa::lookup(triple.clone())
        .unwrap_or_else(|e| sess.dcx().fatal(format!("cranelift: {e}")));
    // Target features → ISA flags. `sess.rust_target_features` holds the
    // effective set (spec baseline + `-Ctarget-cpu` + `-Ctarget-feature`).
    let tf = |rust: &str| {
        sess.rust_target_features
            .contains(&Symbol::intern(rust))
    };
    let isa_feats: &[(&str, &str)] = match triple.architecture {
        target_lexicon::Architecture::Aarch64(_) => &[
            ("lse", "has_lse"),
            ("dotprod", "has_dotprod"),
            ("i8mm", "has_i8mm"),
            ("fp16", "has_fp16"),
            ("bf16", "has_bf16"),
            ("bti", "use_bti"),
        ],
        // The VEX families (avx/avx2/fma/avx512*) are mapped by default on
        // real hardware: they unlock the 3-operand encodings and, under
        // AVX2/AVX512F, the wide-vector lowerings (loopvec probes the
        // resulting ISA flags per function; `WIDE_VECTOR_BITS` tracks the
        // ceiling). `PLIRON_X64_VEX=0` opts out -- e.g. under Rosetta, where
        // VEX-128 encodings translate ~2x slower than legacy SSE.
        // BMI1/BMI2 stay: GPR VEX (mulx/shlx/…) measures fast under Rosetta.
        target_lexicon::Architecture::X86_64 => &[
            ("sse3", "has_sse3"),
            ("ssse3", "has_ssse3"),
            ("sse4.1", "has_sse41"),
            ("sse4.2", "has_sse42"),
            ("pclmulqdq", "has_pclmulqdq"),
            ("sha", "has_sha"),
            ("popcnt", "has_popcnt"),
            ("bmi1", "has_bmi1"),
            ("bmi2", "has_bmi2"),
            ("lzcnt", "has_lzcnt"),
            ("cmpxchg16b", "has_cmpxchg16b"),
        ],
        _ => &[],
    };
    for &(rust, flag) in isa_feats {
        if tf(rust) {
            isa.enable(flag)
                .unwrap_or_else(|e| sess.dcx().fatal(format!("cranelift flag {flag}: {e}")));
        }
    }
    // VEX encodings on x64, default-on (see the comment on the flag table
    // above); PLIRON_X64_VEX=0 opts out.
    if triple.architecture == target_lexicon::Architecture::X86_64
        && !crate::env_is("PLIRON_X64_VEX", "0")
    {
        for &(rust, flag) in &[
            ("avx", "has_avx"),
            ("avx2", "has_avx2"),
            ("fma", "has_fma"),
            ("avx512f", "has_avx512f"),
            ("avx512bw", "has_avx512bw"),
            ("avx512vl", "has_avx512vl"),
            ("avx512dq", "has_avx512dq"),
            ("avx512bitalg", "has_avx512bitalg"),
            ("avx512vbmi", "has_avx512vbmi"),
            ("avx512vnni", "has_avx512vnni"),
            ("avxvnni", "has_avx_vnni"),
        ] {
            if tf(rust) {
                isa.enable(flag)
                    .unwrap_or_else(|e| sess.dcx().fatal(format!("cranelift flag {flag}: {e}")));
            }
        }
        // The wide-vector ceiling follows the enabled VEX level: loopvec
        // emits 256-bit lanes under AVX2 and 512 under AVX512F (its own
        // per-loop caps still apply). 128 leaves the register file xmm-only.
        let wide = if tf("avx512f") {
            512
        } else if tf("avx2") {
            256
        } else {
            128
        };
        // The vendored static only exists with the `x86` codegen feature —
        // `host-arch` gives it on x86 hosts (the only hosts x64 targets
        // build on today; all-arch cross would need a different gate).
        #[cfg(target_arch = "x86_64")]
        cranelift_codegen::isa::x64::WIDE_VECTOR_BITS
            .store(wide, std::sync::atomic::Ordering::Relaxed);
        // Mirror for the noarch opt crate, which can't see the `x86`-
        // feature-gated static (pipeline.rs `x64_wide_bits`).
        pliron_clif_opt::pipeline::X64_WIDE_VECTOR_BITS
            .store(wide, std::sync::atomic::Ordering::Relaxed);
    }
    isa.finish(flags)
        .unwrap_or_else(|e| sess.dcx().fatal(format!("cranelift: {e}")))
}

/// [`lower::Host`] over rustc's session: self-profile activities,
/// diagnostics, and target features.
pub(crate) struct RustcHost<'a> {
    sess: &'a Session,
    prof: Arc<RustcProf>,
}

/// `Session` is not `Sync`; worker threads only see the profiler.
/// `SelfProfilerRef` is itself Arc-backed, so the wrapper is `'static`.
pub(crate) struct RustcProf(pub(crate) SelfProfilerRef);

impl lower::Prof for RustcProf {
    fn activity(&self, nm: &'static str, arg: Option<&str>) -> Box<dyn Send + '_> {
        // Self-profiling off: `generic_activity` already no-ops, but the
        // Box for its dead TimingGuard was one heap alloc per step per
        // function — return the ZST box instead.
        if !self.0.enabled() {
            return Box::new(());
        }
        match arg {
            Some(a) => Box::new(self.0.generic_activity_with_arg(nm, a)),
            None => Box::new(self.0.generic_activity(nm)),
        }
    }
}

impl lower::Host for RustcHost<'_> {
    fn prof(&self) -> Arc<dyn lower::Prof> {
        self.prof.clone()
    }
    fn fatal(&self, msg: String) -> ! {
        self.sess.dcx().fatal(msg)
    }
    fn sse42(&self) -> bool {
        self.sess
            .rust_target_features
            .contains(&Symbol::intern("sse4.2"))
    }
}

/// Install the tracing subscriber when `PLIRON_TRACE` or any legacy
/// diagnostic knob is set. `PLIRON_TRACE` is an
/// [`EnvFilter`](tracing_subscriber::EnvFilter) over our `pliron::*`
/// targets -- `pliron` for everything, `pliron::phase` for per-phase
/// times, `pliron::iropt` for each ir-opt pass, `pliron::step` for every
/// pipeline step (span name = step name), `pliron::fn` per function,
/// `pliron::<pass>` for per-pass diagnostics (what used to be
/// `PLIRON_<PASS>_DEBUG`/`_PROF`), `pliron::stats`, `pliron::timing`,
/// `pliron::facts`, `pliron::dump` for the aggregated report channels.
/// The fmt layer emits each span's `time.busy` on close. Narrow further
/// with grep -- EnvFilter's `[{field=x}]` syntax only gates events
/// *inside* a matching span, not the span's own close line. When no
/// knob is set no subscriber is installed and span/event sites cost a
/// branch or a hash lookup.
///
/// Legacy knob table: `(env var, target, level)` -- setting the var
/// enables that target at that level, so `PLIRON_JT_PROF=1` keeps
/// printing jumpthread phase timings (now as `INFO pliron::jumpthread`).
/// Print-gating knobs only; behavioral knobs stay `env_set` reads.
// r[impl front.trace]
const KNOB_TARGETS: &[(&str, &str, tracing::Level)] = &[
    ("PLIRON_STATS", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_STATS_OPS", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_STATS_WHY", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_STATS_MEMCPY", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_STATS_DEVIRT", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_STATS_XCGU", "pliron::stats", tracing::Level::INFO),
    ("PLIRON_TIMING", "pliron::timing", tracing::Level::INFO),
    ("PLIRON_FACTS", "pliron::facts", tracing::Level::INFO),
    ("PLIRON_DUMP", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_DUMP_OPT", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_CLIF", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_CGDUMP", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_CGDUMP2", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_XPACK_CLIF", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_VCODE", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_WASM_DUMP", "pliron::dump", tracing::Level::INFO),
    ("PLIRON_JT_PROF", "pliron::jumpthread", tracing::Level::INFO),
    (
        "PLIRON_JT_PROF2",
        "pliron::jumpthread",
        tracing::Level::INFO,
    ),
    ("PLIRON_JT_PROF2", "pliron::edgespec", tracing::Level::INFO),
    ("PLIRON_JT_PROF2", "pliron::celim", tracing::Level::INFO),
    ("PLIRON_JT_PROF2", "pliron::loadfwd", tracing::Level::INFO),
    ("PLIRON_DSE_PROF", "pliron::dse", tracing::Level::INFO),
    ("PLIRON_DSE_DUMP", "pliron::dse", tracing::Level::INFO),
    ("PLIRON_ICPROF", "pliron::ifconv", tracing::Level::INFO),
    (
        "PLIRON_CHAIN_PROF",
        "pliron::pipeline",
        tracing::Level::INFO,
    ),
    (
        "PLIRON_SLOTPROM_TIME",
        "pliron::slotprom",
        tracing::Level::INFO,
    ),
    (
        "PLIRON_CACHE_LOG",
        "pliron::stepcache",
        tracing::Level::INFO,
    ),
    ("PLIRON_PGO", "pliron::pgo", tracing::Level::INFO),
    ("PLIRON_PGO_USE", "pliron::pgo", tracing::Level::INFO),
    (
        "PLIRON_DIFFCHECK_VERBOSE",
        "pliron::diffcheck",
        tracing::Level::INFO,
    ),
    (
        "PLIRON_CHECK_DOM",
        "pliron::domcheck",
        tracing::Level::ERROR,
    ),
    (
        "PLIRON_JT_DEBUG",
        "pliron::jumpthread",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_NNDBG", "pliron::pipeline", tracing::Level::DEBUG),
    ("PLIRON_NNDBG", "pliron::lower", tracing::Level::DEBUG),
    (
        "PLIRON_SELTEST_DBG",
        "pliron::jumpthread",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_VEC_DEBUG", "pliron::loopvec", tracing::Level::DEBUG),
    (
        "PLIRON_LOOPVEC_DEBUG",
        "pliron::loopvec",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_XPACK_DEBUG", "pliron::slp", tracing::Level::DEBUG),
    ("PLIRON_TDDBG", "pliron::taildup", tracing::Level::DEBUG),
    (
        "PLIRON_FROZEN_SCAN",
        "pliron::frozen",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_FROZEN_DEBUG",
        "pliron::frozen",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_IDIOM_DEBUG",
        "pliron::loopidiom",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_GATHER_DEBUG",
        "pliron::loopidiom",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_LOOPROT_DEBUG",
        "pliron::looprot",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_INDUCT_DEBUG",
        "pliron::indvars",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_INDUCT_DEBUG",
        "pliron::celim",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_POSTINC_DEBUG",
        "pliron::indvars",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_BCHECK_DEBUG",
        "pliron::bcheck",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_UNSWITCH_DEBUG",
        "pliron::unswitch",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_UNROLL_DEBUG",
        "pliron::unroll",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_SLOTPROM_WHY",
        "pliron::slotprom",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_MEMSPEC_DEBUG",
        "pliron::memspec",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_IFCONV_DEBUG",
        "pliron::ifconv",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_GEDBG", "pliron::guardelim", tracing::Level::DEBUG),
    ("PLIRON_XIDBG", "pliron::xoridem", tracing::Level::DEBUG),
    (
        "PLIRON_EDGESPEC_DEBUG",
        "pliron::edgespec",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_CELIM_DEBUG", "pliron::celim", tracing::Level::DEBUG),
    ("PLIRON_CGDBG", "pliron::callgvn", tracing::Level::DEBUG),
    (
        "PLIRON_NOCAPDBG",
        "pliron::nocapture",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_CONSTBR_DEBUG",
        "pliron::constbr",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_SWITCHMAP_DEBUG",
        "pliron::switchmap",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_DEBUG_FP", "pliron::lib", tracing::Level::DEBUG),
    (
        "PLIRON_DIVCONST_DEBUG",
        "pliron::divconst",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_DSE_DEBUG", "pliron::dse", tracing::Level::DEBUG),
    (
        "PLIRON_IVREFOLD_DEBUG",
        "pliron::ivrefold",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_LFDEBUG", "pliron::loadfwd", tracing::Level::DEBUG),
    ("PLIRON_LF_DEBUG", "pliron::loadfwd", tracing::Level::DEBUG),
    ("PLIRON_LICM_DEBUG", "pliron::licm", tracing::Level::DEBUG),
    ("PLIRON_LICM_DEBUG2", "pliron::licm", tracing::Level::DEBUG),
    (
        "PLIRON_PHI_DEBUG",
        "pliron::sameargs",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_SA_DEBUG", "pliron::sameargs", tracing::Level::DEBUG),
    ("PLIRON_PINMISS", "pliron::sroa", tracing::Level::DEBUG),
    ("PLIRON_SROA_WHYFN", "pliron::stats", tracing::Level::INFO),
    (
        "PLIRON_PUNROLL_DEBUG",
        "pliron::punroll",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_RF_DEBUG",
        "pliron::rangefold",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_SHAPE_DEBUG",
        "pliron::pipeline",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_SLOTMERGE_DEBUG",
        "pliron::slotmerge",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_SPEC_DEBUG", "pliron::spec", tracing::Level::DEBUG),
    ("PLIRON_WM_PROF", "pliron::clifpeep", tracing::Level::INFO),
    ("PLIRON_WM_SIZES", "pliron::clifpeep", tracing::Level::DEBUG),
    (
        "PLIRON_WEBMERGE_REL",
        "pliron::clifpeep",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_WIDE_DEBUG",
        "pliron::scalarize",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_CONSTDBG", "pliron::lower", tracing::Level::DEBUG),
    (
        "PLIRON_OPT_BISECT_DEBUG",
        "pliron::cfg",
        tracing::Level::DEBUG,
    ),
    (
        "PLIRON_INLINE_VERBOSE",
        "pliron::inline",
        tracing::Level::DEBUG,
    ),
    ("PLIRON_WASM_VERBOSE", "pliron::wasm", tracing::Level::DEBUG),
];

// r[impl par.cfg.trace]
fn tracing_init() {
    let mut filter = String::new();
    if let Ok(t) = std::env::var("PLIRON_TRACE") {
        filter = t;
    }
    for &(var, target, level) in KNOB_TARGETS {
        if std::env::var_os(var).is_some() {
            if !filter.is_empty() {
                filter.push(',');
            }
            filter.push_str(target);
            filter.push('=');
            // `PLIRON_UNROLL_DEBUG=3` was the deepest spew tier; keep it
            // reachable behind `trace` now that levels unify there.
            let level = if var == "PLIRON_UNROLL_DEBUG" && std::env::var(var).as_deref() == Ok("3")
            {
                tracing::Level::TRACE
            } else {
                level
            };
            filter.push_str(level.as_str());
        }
    }
    if filter.is_empty() {
        return;
    }
    pliron_cfg::mark_tracing_on();
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::builder().parse_lossy(filter);
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
                .with_ansi(false)
                // Bare messages: the filter already scopes output, and
                // test.sh/bench grep stats/facts/timing lines verbatim.
                .with_level(false)
                .with_target(false)
                .without_time()
                .compact(),
        )
        .with(filter)
        .try_init();
}

/// Wrap an ir-opt pass call in a tracing span: `PLIRON_TRACE=pliron::iropt`
/// prints each pass's `time.busy` on span close (see `tracing_init`).
macro_rules! pt {
    ($prof:expr, $cgu:expr, $n:literal, $e:expr) => {{
        let _s = tracing::info_span!(target: "pliron::iropt", $n).entered();
        // Same interval in rustc's self-profile: `-Zself-profile` shows
        // `pliron_ir_<pass>` next to LLVM's own `LLVM_*` activities.
        let _pg = $prof.generic_activity(concat!("pliron_ir_", $n));
        let _t = std::time::Instant::now();
        // `PLIRON_TIMING_CPU`: the pass's thread CPU time instead of wall
        // (reporting only, as for the CLIF steps).
        let _c = pliron_cfg::step_cpu_timing_on().then($crate::thread_cpu_ms);
        let _r = $e;
        let _ms = match _c {
            Some(c) => $crate::thread_cpu_ms() - c,
            None => _t.elapsed().as_secs_f64() * 1e3,
        };
        pliron_cfg::trace($n, _ms, $cgu);
        if pliron_cfg::env_set("PLIRON_MEM_MARK") {
            pliron_cfg::mark(concat!("pass ", $n));
        }
        _r
    }};
}
pub(crate) use pt;

// r[impl front.finish]
fn finish_module(cx: CodegenCx<'_>, name: &str) -> PlironModule {
    let cfg = cgupool::CrateCfg::new(cx.tcx);
    let mut ctx = cx.pctx.into_inner();
    let mut st = cx.st.into_inner();
    let (ir, lto_ir) = cgupool::finish_pre(&mut ctx, &mut st, cx.module, name, &cfg);
    let (mut ctx, mut st, ir, lto_ir, iropt) = if cfg.optimize {
        let _siro = tracing::info_span!(target: "pliron::phase", "iropt").entered();
        let _pgiro = cx.tcx.sess.prof.generic_activity("pliron_iropt");
        let t = std::time::Instant::now();
        if cfg.xfacts {
            let ord = cgupool::ord_of(name);
            cgupool::iropt_head(
                &mut ctx,
                &mut st,
                &cx.tcx.sess.prof,
                name,
                &cfg,
                cgupool::FactsMode::Publish(ord),
            );
            let head_t = t.elapsed();
            let (mut ctx, mut st, ir, lto_ir) = match cgupool::serial_publish_or_defer(
                name.to_string(),
                ord,
                ctx,
                st,
                cx.module,
                ir,
                lto_ir,
                head_t,
            ) {
                Ok(v) => v,
                Err(key) => {
                    return PlironModule {
                        obj: Vec::new(),
                        ir: String::new(),
                        asm: String::new(),
                        lto_ir: None,
                        pending: Some(key),
                    };
                }
            };
            let t2 = std::time::Instant::now();
            cgupool::iropt_tail(
                &mut ctx,
                &mut st,
                &cx.tcx.sess.prof,
                name,
                &cfg,
                Some(cgupool::Adopt { lo: 0, ord, all: false, digest: false }),
            );
            (ctx, st, ir, lto_ir, head_t + t2.elapsed())
        } else {
            cgupool::iropt_head(
                &mut ctx,
                &mut st,
                &cx.tcx.sess.prof,
                name,
                &cfg,
                cgupool::FactsMode::Skip,
            );
            cgupool::iropt_tail(&mut ctx, &mut st, &cx.tcx.sess.prof, name, &cfg, None);
            (ctx, st, ir, lto_ir, t.elapsed())
        }
    } else {
        (ctx, st, ir, lto_ir, std::time::Duration::ZERO)
    };
    let host = RustcHost {
        sess: cx.tcx.sess,
        prof: Arc::new(RustcProf(cx.tcx.sess.prof.clone())),
    };
    let fin = cgupool::finish_b(
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        cx.module,
        name,
        &cfg,
        &host,
        ir,
        lto_ir,
        iropt,
    );
    if cfg.optimize && cfg.xfacts {
        xdedup::record_cgu_obj(name, cgupool::ord_of(name), &fin.obj);
    }
    PlironModule {
        obj: fin.obj,
        ir: fin.ir,
        asm: fin.asm,
        lto_ir: fin.lto_ir,
        pending: None,
    }
}

/// Whether a rustc target feature is enabled in the *base* target machine:
/// the arch baseline, the spec's `features` string, or the spec/`-C` cpu.
fn base_has_feature(sess: &rustc_session::EarlySession, feature: &str) -> bool {
    // The spec `features` string is a comma-separated "+x"/"-y" list; a later
    // entry wins. An explicit `-feat` suppresses even a cpu-implied feature.
    let mut spec = None;
    for f in sess.target.features.split(',') {
        let n = f.strip_prefix('+').or_else(|| f.strip_prefix('-'));
        if n == Some(feature) {
            spec = Some(f.starts_with('+'));
        }
    }
    if let Some(v) = spec {
        return v;
    }
    let baseline: &[&str] = match sess.target.arch {
        // x86_64 mandates SSE2; rustc requires fxsr/x87 on top.
        rustc_target::spec::Arch::X86_64 => &["fxsr", "sse", "sse2", "x87"],
        // Every aarch64 platform chip has NEON; rustc ties `fp-armv8` to it.
        rustc_target::spec::Arch::AArch64 => &["neon", "fp-armv8"],
        _ => &[],
    };
    if baseline.contains(&feature) {
        return true;
    }
    let cpu = sess
        .opts
        .cg
        .target_cpu
        .as_deref()
        .unwrap_or(&sess.target.cpu);
    if cpu == "native" {
        return native_has_feature(sess, feature);
    }
    cpu_features(cpu).contains(&feature)
}
/// `-Ctarget-cpu=native`: LLVM would expand the host cpu name; we probe the
/// host directly. Only meaningful when compiling for the host arch.
fn native_has_feature(sess: &rustc_session::EarlySession, feature: &str) -> bool {
    use rustc_target::spec::Arch;
    match sess.target.arch {
        #[cfg(target_arch = "aarch64")]
        Arch::AArch64 => match feature {
            "aes" => std::arch::is_aarch64_feature_detected!("aes"),
            "dotprod" => std::arch::is_aarch64_feature_detected!("dotprod"),
            "fcma" => std::arch::is_aarch64_feature_detected!("fcma"),
            "fp16" => std::arch::is_aarch64_feature_detected!("fp16"),
            "i8mm" => std::arch::is_aarch64_feature_detected!("i8mm"),
            "lse" => std::arch::is_aarch64_feature_detected!("lse"),
            "neon" => true,
            "rcpc" => std::arch::is_aarch64_feature_detected!("rcpc"),
            "sha2" => std::arch::is_aarch64_feature_detected!("sha2"),
            "sha3" => std::arch::is_aarch64_feature_detected!("sha3"),
            _ => false,
        },
        #[cfg(target_arch = "x86_64")]
        Arch::X86_64 => match feature {
            "sse3" => std::arch::is_x86_feature_detected!("sse3"),
            "ssse3" => std::arch::is_x86_feature_detected!("ssse3"),
            "sse4.1" => std::arch::is_x86_feature_detected!("sse4.1"),
            "sse4.2" => std::arch::is_x86_feature_detected!("sse4.2"),
            "pclmulqdq" => std::arch::is_x86_feature_detected!("pclmulqdq"),
            "sha" => std::arch::is_x86_feature_detected!("sha"),
            "avx" => std::arch::is_x86_feature_detected!("avx"),
            "avx2" => std::arch::is_x86_feature_detected!("avx2"),
            "fma" => std::arch::is_x86_feature_detected!("fma"),
            "popcnt" => std::arch::is_x86_feature_detected!("popcnt"),
            "bmi1" => std::arch::is_x86_feature_detected!("bmi1"),
            "bmi2" => std::arch::is_x86_feature_detected!("bmi2"),
            "lzcnt" => std::arch::is_x86_feature_detected!("lzcnt"),
            "cmpxchg16b" => std::arch::is_x86_feature_detected!("cmpxchg16b"),
            _ => false,
        },
        _ => false,
    }
}
/// rustc `-Ctarget-cpu` names → feature sets, for the cpus whose properties
/// feed cranelift lowering. Only entries we can state confidently go here;
/// anything else falls back to the spec baseline.
// r[impl front.target.cpu]
fn cpu_features(cpu: &str) -> &'static [&'static str] {
    // x86-64 psABI levels: each arm lists entry-point features only —
    // `internal_target_features` expands the implied closure
    // (avx2 → avx → sse4.2 → … → sse2), so the v2 non-SIMD extras are the
    // only ones repeated per tier.
    const X64_V2: &[&str] = &["cmpxchg16b", "lahfsahf", "popcnt", "sse4.2"];
    const X64_AVX: &[&str] = &["avx", "cmpxchg16b", "lahfsahf", "popcnt"];
    const X64_V3: &[&str] = &[
        "avx2",
        "bmi1",
        "bmi2",
        "f16c",
        "fma",
        "lzcnt",
        "movbe",
        "cmpxchg16b",
        "lahfsahf",
        "popcnt",
    ];
    const X64_V4: &[&str] = &[
        "avx2",
        "bmi1",
        "bmi2",
        "f16c",
        "fma",
        "lzcnt",
        "movbe",
        "cmpxchg16b",
        "lahfsahf",
        "popcnt",
        "avx512bw",
        "avx512cd",
        "avx512dq",
        "avx512vl",
    ];
    const X64_V4_EXT: &[&str] = &[
        "avx2",
        "bmi1",
        "bmi2",
        "f16c",
        "fma",
        "lzcnt",
        "movbe",
        "cmpxchg16b",
        "lahfsahf",
        "popcnt",
        "avx512bw",
        "avx512cd",
        "avx512dq",
        "avx512vl",
        "avx512bitalg",
        "avx512vbmi",
        "avx512vnni",
    ];
    match cpu {
        // Apple tiers seed the same entry features LLVM's cpu model does;
        // `internal_target_features` expands the v8.xa closure
        // (v8.1a → crc/lse/rdm/pan/lor/vh, v8.4a → dotprod/dit/flagm, ...),
        // matching `rustc --print cfg -Ctarget-cpu=<name>` under stock.
        // A12 generation: ARMv8.3-era (no dotprod in LLVM's A12 model).
        "apple-a12" | "apple-s4" | "apple-s5" => {
            &["aes", "sha2", "fp16", "fcma", "pmuv3", "v8.3a"]
        }
        // A13 generation: FEAT_SHA3 arrives, v8.4a + lse2/rcpc2.
        "apple-a13" | "apple-s6" | "apple-s7" | "apple-s8" => &[
            "aes", "sha2", "sha3", "fp16", "fhm", "fcma", "lse2", "rcpc2", "pmuv3", "v8.4a",
        ],
        // A14/M1: adds frintts, flagm2, ssbs, sb, dpb2 over A13.
        "apple-a14" | "apple-m1" => &[
            "aes", "sha2", "sha3", "fp16", "fhm", "fcma", "frintts", "flagm2", "lse2",
            "rcpc2", "pmuv3", "ssbs", "sb", "dpb2", "v8.4a",
        ],
        // A15/M2 generation: v8.6a pulls bf16+i8mm (+bti/ssbs/sb/dpb2 via v8.5a).
        "apple-a15" | "apple-a16" | "apple-a17" | "apple-s9" | "apple-s10" | "apple-s11"
        | "apple-m2" | "apple-m3" => &[
            "aes", "sha2", "sha3", "fp16", "fhm", "fcma", "frintts", "flagm2", "lse2",
            "rcpc2", "pmuv3", "ecv", "v8.6a",
        ],
        // M4/A18-class: v8.7a (+wfxt) and SME2.
        "apple-m4" | "apple-a18" => &[
            "aes", "sha2", "sha3", "fp16", "fhm", "fcma", "frintts", "flagm2", "lse2",
            "rcpc2", "pmuv3", "ecv", "sme", "sme2", "sme-f64f64", "sme-i16i64", "v8.7a",
        ],
        // apple-latest (A18 Pro): M4 + cssc/hbc/mte and the remaining SME2
        // sub-features.
        "apple-latest" => &[
            "aes", "sha2", "sha3", "fp16", "fhm", "fcma", "frintts", "flagm2", "lse2",
            "rcpc2", "pmuv3", "ecv", "sme", "sme2", "sme-f64f64", "sme-i16i64",
            "sme-b16b16", "sme-f16f16", "sme2p1", "sve-b16b16", "cssc", "hbc", "mte",
            "v8.7a",
        ],
        // SSSE3-era (Core 2, original Atom): no SSE4.
        "core2" | "bonnell" | "saltwell" => &["cmpxchg16b", "lahfsahf", "ssse3"],
        // SSE4.1-era (Penryn; also the x86_64-apple-darwin spec default).
        "penryn" => &["cmpxchg16b", "lahfsahf", "sse4.1"],
        // SSE4.2-era Intel (v2): Nehalem/Westmere and friends.
        "x86-64-v2" | "nehalem" | "corei7" | "westmere" | "silvermont" | "slm" | "goldmont"
        | "goldmont-plus" | "tremont" => X64_V2,
        // AVX without AVX2: Sandy Bridge/Ivy Bridge and the matching AMD.
        "sandybridge" | "corei7-avx" | "ivybridge" | "core-avx-i" | "bdver1" | "bdver2"
        | "btver2" => X64_AVX,
        // AVX2-class (v3): Haswell onward, Zen 1–3, recent E-cores.
        "x86-64-v3" | "haswell" | "core-avx2" | "broadwell" | "skylake" | "kabylake"
        | "coffeelake" | "cometlake" | "whiskeylake" | "amberlake" | "alderlake" | "raptorlake"
        | "meteorlake" | "arrowlake" | "arrowlake-s" | "lunarlake" | "pantherlake"
        | "sierraforest" | "grandridge" | "clearwaterforest" | "gracemont" | "bdver4"
        | "znver1" | "znver2" | "znver3" => X64_V3,
        // AVX-512 F/BW/CD/DQ/VL (v4): Skylake-SP through Cascade/Cooper Lake.
        "x86-64-v4" | "skylake-avx512" | "cascadelake" | "cooperlake" => X64_V4,
        // v4 plus the VNNI/VBMI/BITALG extensions Cranelift has flags for
        // (Ice Lake onward, Zen 4/5).
        "icelake-client" | "icelake-server" | "tigerlake" | "rocketlake" | "sapphirerapids"
        | "emeraldrapids" | "graniterapids" | "graniterapids-d" | "diamondrapids" | "znver4"
        | "znver5" => X64_V4_EXT,
        _ => &[],
    }
}
impl CodegenBackend for PlironCodegenBackend {
    fn name(&self) -> &'static str {
        "pliron"
    }

    // `Session::lto` doesn't exist yet: `init` sees only the early
    // session, so it reads `-Clto` from the options directly.
    #[cfg_attr(rustc_in_tree, allow(rustc::bad_opt_access))]
    // r[impl front.target.features]
    // r[impl front.target.f16]
    // r[impl front.lto]
    // r[impl native.lto.thin]
    // r[impl par.cfg.version]
    fn init(
        &mut self,
        sess: &rustc_session::EarlySession,
    ) -> (rustc_session::CodegenBackendInit, TargetConfig) {
        tracing_init();
        // Which source tree built this dylib (harness/src-rev.sh) — check it
        // before trusting a self-host or bisect result.
        if pliron_cfg::env_set("PLIRON_VERSION") {
            eprintln!("pliron backend {}", env!("PLIRON_SRC_REV"));
        }
        types::PTR32.store(
            sess.target.pointer_width == 32,
            std::sync::atomic::Ordering::Relaxed,
        );
        use rustc_target::spec::{Arch, Os};
        // Base-target features: the arch baseline, plus whatever the spec's
        // `features` string / `cpu` name imply, plus `-Ctarget-feature` (parsed
        // and validated by the helper against rustc's feature names).
        let feats = match sess.target.arch {
            Arch::X86_64 | Arch::AArch64 if sess.target.os != Os::None => {
                rustc_codegen_ssa::target_features::rust_target_features::<0>(
                    sess,
                    |_| Default::default(),
                    |feature| base_has_feature(sess, feature),
                )
            }
            Arch::Wasm32 => {
                let fs = wasm::target_features(&sess.target, &sess.opts);
                types::NATIVE_SIMD.store(
                    fs.iter().any(|f| f == "simd128"),
                    std::sync::atomic::Ordering::Relaxed,
                );
                fs.iter().map(|f| Symbol::intern(f)).collect()
            }
            _ => Default::default(),
        };
        let target_config = TargetConfig {
            rust_target_features: feats,
            has_reliable_f16: false,
            has_reliable_f16_math: false,
            has_reliable_f16b: false,
            has_reliable_f128: false,
            has_reliable_f128_math: false,
        };
        // No ThinLTO: rustc then never runs thin-local LTO at opt-level > 0,
        // and `-Clto=thin` falls back to fat LTO (`lto.rs`), with a warning.
        let init = rustc_session::CodegenBackendInit {
            // `PLIRON_XFACTS_ALL=1`: accept thin-local LTO, whose barrier
            // (`run_thin_lto` runs once every module is optimized) is the
            // two-phase facts split — `optimize` publishes, the thin step
            // adopts from every CGU and lowers. Real cross-crate ThinLTO
            // stays unsupported: under an explicit `-Clto=thin` (cargo's
            // `lto = "thin"`, nushell) we claim no ThinLTO, so rustc falls
            // back to fat LTO as without the flag instead of reaching
            // `run_thin_lto` with other crates' rlibs.
            thin_lto_supported: pliron_cfg::env_is("PLIRON_XFACTS_ALL", "1")
                && sess.opts.cg.lto != rustc_session::config::LtoCli::Thin,
            // The fork's knob drops LTO requests entirely; the self-hosted
            // build keeps doing that until fat LTO is verified in-tree.
            #[cfg(rustc_in_tree)]
            fat_lto_supported: false,
            ..Default::default()
        };
        (init, target_config)
    }

    // `PLIRON_FIELD_ORDER=<file>`: profile-guided field order wraps
    // `layout_of`. Unset, no provider is touched.
    fn provide(&self, providers: &mut rustc_middle::util::Providers) {
        field_order::provide(providers);
        // Profile-use builds: profiled indirect-call targets become
        // instantiable downstream (`reachable_set`).
        devirt::provide(providers);
    }

    fn target_cpu(&self, _sess: &Session) -> String {
        "generic".to_string()
    }

    fn codegen_crate(&self, tcx: TyCtxt<'_>) -> Box<dyn Any> {
        pliron::cols::set_compact(pass_enabled("PLIRON_COLMAP_HASH"));
        pliron_cfg::jearena::codegen_start();
        if cgupool::enabled(tcx) {
            cgupool::begin(tcx);
        } else {
            // Even on the serial path, populate deterministic `ord_by_name` so
            // interleaved / parallel frontend submission never alters xfacts.
            cgupool::begin_serial(tcx);
        }
        Box::new(codegen_crate(self.clone(), tcx))
    }

    fn join_codegen(
        &self,
        ongoing_codegen: Box<dyn Any>,
        sess: &Session,
        incr_comp_session: Option<&mut IncrCompSession>,
    ) -> Box<dyn Any> {
        let r = ongoing_codegen
            .downcast::<rustc_codegen_ssa::back::write::OngoingCodegen<PlironCodegenBackend>>()
            .expect("expected PlironCodegenBackend's OngoingCodegen")
            .join(sess, incr_comp_session);
        // Drain any Stage-B jobs deferred so workers never held jobserver
        // tokens waiting on unsubmitted CGUs.
        cgupool::finish_deferred(sess);
        // Independently verify every `PLIRON_XDEDUP` election against the
        // actual emitted object symbol tables (unconditional when active).
        xdedup::verify_crate(sess);
        // `PLIRON_FIELD_HEAT`: every CGU is done, append the crate's totals.
        field_order::flush();
        if cgucache::on() {
            tracing::info!(target: "pliron::cgucache", "{}", cgucache::stats_line());
        }
        r
    }

    fn perform_lto(
        &self,
        pending_lto: Box<dyn Any>,
        sess: &Session,
        incr_comp_session: Option<&mut IncrCompSession>,
        crate_info: &CrateInfo,
    ) -> CompiledModules {
        pending_lto
            .downcast::<rustc_codegen_ssa::back::write::PendingLto<PlironCodegenBackend>>()
            .expect("expected PlironCodegenBackend's PendingLto")
            .perform_lto(sess, incr_comp_session, crate_info)
    }
}

impl ExtraBackendMethods for PlironCodegenBackend {
    type Module = PlironModule;

    // r[impl front.alloc-shim]
    // r[impl native.win.crtfree]
    fn codegen_allocator<'tcx>(
        &self,
        tcx: TyCtxt<'tcx>,
        module_name: &str,
        methods: &[AllocatorMethod],
    ) -> PlironModule {
        let cx = CodegenCx::new(tcx, module_name, None);
        let usize = cx.type_isize();
        let ptr = cx.type_ptr();
        for method in methods {
            let mut types = Vec::new();
            for input in method.inputs.iter() {
                match input.ty {
                    AllocatorTy::Layout => {
                        types.push(usize);
                        types.push(usize);
                    }
                    AllocatorTy::Ptr => types.push(ptr),
                    AllocatorTy::Usize => types.push(usize),
                    AllocatorTy::Never | AllocatorTy::ResultPtr | AllocatorTy::Unit => {
                        panic!("invalid allocator arg")
                    }
                }
            }
            let output = match method.output {
                AllocatorTy::ResultPtr => Some(ptr),
                AllocatorTy::Never | AllocatorTy::Unit => None,
                _ => panic!("invalid allocator output"),
            };
            let from = mangle_internal_symbol(tcx, &global_fn_name(method.name));
            let to = mangle_internal_symbol(tcx, &default_fn_name(method.name));
            if !asm::alloc_shim_jump(&cx, &from, &to) {
                wrapper(&cx, &from, Some(&to), &types, output);
            }
        }
        wrapper(
            &cx,
            &mangle_internal_symbol(tcx, NO_ALLOC_SHIM_IS_UNSTABLE),
            None,
            &[],
            None,
        );
        let coff = tcx.sess.target.options.binary_format == rustc_target::spec::BinaryFormat::Coff;
        // PLIRON_CRTFREE: emit the static-CRT bits msvcrt.lib/vcruntime
        // normally supply -- the TLS directory anchor (_tls_used), TLS index
        // slot, template boundary markers, _fltused, and the PE entry
        // thunks -- so `rust-lld` plus synthesized import libraries (see
        // tools/mkwinlibs) need nothing from a Visual Studio install.
        // Opt-in: a stock `link.exe` + real CRT link resolves the same
        // symbols from msvcrt.lib, so emitting the stubs unconditionally
        // produces `__security_cookie` LNK2005/ucrtbase LNK1104 dupes.
        let crtfree = coff && pliron_cfg::env_is("PLIRON_CRTFREE", "1");
        if crtfree {
            let i32t = cx.type_i32();
            let ptr = cx.type_ptr();
            let mk = |name: &str,
                      ty,
                      init: pliron_ir_opt::state::ConstVal,
                      mutable: bool,
                      tls: bool,
                      section: Option<&str>| {
                cx.declare_global(
                    name,
                    context::GlobalInfo {
                        ty,
                        init: Some(cx.new_value(ty, init)),
                        align: 8,
                        mutable,
                        tls,
                        linkage: Linkage::Export,
                        used: true,
                        section: section.map(|s| s.to_string()),
                    },
                );
            };
            // `_tls_start` must anchor the merged .tls region: a plain
            // (non-TLS) byte in an unsuffixed `.tls` section. Cranelift
            // emits real TLS data as `.tls$$subsection`, which sorts after
            // plain `.tls`, so this marker always precedes every TLS var.
            mk(
                "_tls_start",
                cx.type_array(cx.type_i8(), 1),
                context::ConstVal::Zero,
                true,
                false,
                Some(".tls"),
            );
            mk(
                "_tls_index",
                i32t,
                context::ConstVal::Zero,
                true,
                false,
                None,
            );
            mk(
                "_pliron_tls_cbs",
                cx.type_array(ptr, 1),
                context::ConstVal::Zero,
                false,
                false,
                None,
            );
            // IMAGE_TLS_DIRECTORY64: {StartRaw, EndRaw, IndexAddr, CbAddr,
            // ZeroFill: u32, Flags: u32}
            let dirty = cx.type_struct(&[ptr, ptr, ptr, ptr, i32t, i32t], false);
            let dirinit = cx.new_value(
                dirty,
                context::ConstVal::Agg(vec![
                    cx.sym_addr("_tls_start"),
                    cx.sym_addr("_tls_end"),
                    cx.sym_addr("_tls_index"),
                    cx.sym_addr("_pliron_tls_cbs"),
                    cx.new_value(i32t, context::ConstVal::Bits(0)),
                    cx.new_value(i32t, context::ConstVal::Bits(0)),
                ]),
            );
            cx.declare_global(
                "_tls_used",
                context::GlobalInfo {
                    ty: dirty,
                    init: Some(dirinit),
                    align: 8,
                    mutable: false,
                    tls: false,
                    linkage: Linkage::Export,
                    used: true,
                    section: None,
                },
            );
            // Not a TLS datum -- plain data in a `.tls$ZZZ`-named section,
            // which the linker sorts to the end of the merged .tls region.
            mk(
                "_tls_end",
                cx.type_array(cx.type_i8(), 1),
                context::ConstVal::Zero,
                true,
                false,
                Some(".tls$ZZZ"),
            );
            mk(
                "_fltused",
                i32t,
                context::ConstVal::Bits(0),
                false,
                false,
                None,
            );
            mk(
                "??_7type_info@@6B@",
                cx.type_array(ptr, 2),
                context::ConstVal::Zero,
                false,
                false,
                None,
            );
            // GS stack-cookie symbols for foreign objects built with /GS
            // (e.g. winapi's alloca.o). Cookie is the MSVC default sentinel;
            // __GSHandlerCheck returning 1 (ExceptionContinueSearch) is
            // correct for unwinding, it just skips cookie validation.
            mk(
                "__security_cookie",
                cx.type_isize(),
                context::ConstVal::Bits(0x2B99_2DDF_A232),
                false,
                false,
                None,
            );
            {
                let gsty = cx.type_func(&[ptr, ptr, ptr, ptr], i32t);
                let f =
                    cx.declare_fn_sym("__GSHandlerCheck", gsty, Linkage::Export, Exts::default());
                let bb = Builder::append_block(&cx, f, "entry");
                let mut bx = Builder::build(&cx, bb);
                bx.ret(bx.const_uint(i32t, 1));
            }
            {
                let ckty = cx.type_func(&[ptr], cx.type_void());
                let f = cx.declare_fn_sym(
                    "__security_check_cookie",
                    ckty,
                    Linkage::Export,
                    Exts::default(),
                );
                let bb = Builder::append_block(&cx, f, "entry");
                let mut bx = Builder::build(&cx, bb);
                let cookie = bx.get_param(0);
                let want = bx.load(
                    ptr,
                    cx.sym_addr("__security_cookie"),
                    rustc_abi::Align::EIGHT,
                );
                let ok = bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntEQ, cookie, want);
                let good = bx.append_sibling_block("ok");
                let bad = bx.append_sibling_block("bad");
                bx.cond_br(ok, good, bad);
                bx.switch_to_block(good);
                bx.ret_void();
                bx.switch_to_block(bad);
                bx.call_sym("__report_gsfailure", cx.type_void(), &[cookie]);
                bx.ret_void();
            }

            let cts = tcx.crate_types();
            let exec = cts.contains(&rustc_structures::CrateType::Executable);
            let dylib = cts.contains(&rustc_structures::CrateType::Dylib)
                || cts.contains(&rustc_structures::CrateType::Cdylib);
            let void = cx.type_void();
            if exec {
                for entry in [
                    "mainCRTStartup",
                    "wmainCRTStartup",
                    "WinMainCRTStartup",
                    "wWinMainCRTStartup",
                ] {
                    let sty = cx.type_func(&[], void);
                    let f = cx.declare_fn_sym(entry, sty, Linkage::Export, Exts::default());
                    let bb = Builder::append_block(&cx, f, "entry");
                    let mut bx = Builder::build(&cx, bb);
                    let z = bx.const_uint(i32t, 0);
                    let np = bx.const_null(ptr);
                    let r = bx.call_sym("main", i32t, &[z, np, np]);
                    bx.call_sym("ExitProcess", void, &[r]);
                    bx.ret_void();
                }
            }
            if dylib {
                let sty = cx.type_func(&[ptr, i32t, ptr], i32t);
                let f =
                    cx.declare_fn_sym("_DllMainCRTStartup", sty, Linkage::Export, Exts::default());
                let bb = Builder::append_block(&cx, f, "entry");
                let mut bx = Builder::build(&cx, bb);
                let one = bx.const_uint(i32t, 1);
                bx.ret(one);
            }
        }
        if tcx.sess.panic_strategy() == rustc_target::spec::PanicStrategy::Unwind && coff {
            // TLS slot driving emulated EH on COFF: `{ flag: i32, _pad: i32,
            // exn: ptr, buf: [u8; 32] }` -- the buffer holds a copy of
            // `panic_unwind::seh::Exception` made at the throw site so it
            // outlives the unwound frame. See `eh_tls`/`eh_check` in lower.rs.
            let ty = cx.type_array(cx.type_i8(), 48);
            let init = cx.new_value(ty, context::ConstVal::Bytes(vec![0; 48]));
            cx.declare_global(
                "__pliron_eh",
                context::GlobalInfo {
                    ty,
                    init: Some(init),
                    align: 8,
                    mutable: true,
                    tls: true,
                    linkage: Linkage::Export,
                    used: false,
                    section: None,
                },
            );
            if pliron_cfg::pass_enabled("PLIRON_SEH") {
                // docs/seh-design.md: SEH personality named by .xdata
                // EHANDLER. Handler data = {u32 n, {u32 begin, u32 end,
                // u32 target}[n]}, image-relative code addresses; claim when
                // begin <= ControlPc-ImageBase < end. On claim, copy the
                // 24-byte `panic_unwind::seh::Exception` into __pliron_eh's
                // buffer (+16; the thrower's frame is about to be unwound),
                // point exn (+8) at the copy, stash the ThrowInfo (SEH_TI)
                // for a rethrow, and resume at the pad the way
                // `__C_specific_handler` resumes an `__except`:
                // `RtlUnwindEx(EstablisherFrame, ImageBase + target,
                // ExceptionRecord, exn, dc->ContextRecord, dc->HistoryTable)`
                // runs the intermediate frames' cleanups and does not
                // return. (A handler may only return Continue/Search; the
                // claim is the unwind itself.)
                let i32t = cx.type_i32();
                let ptr = cx.type_ptr();
                let sty = cx.type_func(&[ptr, ptr, ptr, ptr], i32t);
                let f = cx.declare_fn_sym(
                    "__pliron_seh_personality",
                    sty,
                    Linkage::Export,
                    Exts::default(),
                );
                let bb = Builder::append_block(&cx, f, "entry");
                let mut bx = Builder::build(&cx, bb);
                let isz = cx.type_isize();
                let _i8t = cx.type_i8();
                let a1 = rustc_abi::Align::ONE;
                let one_u32 = bx.const_uint(i32t, 1);
                let rec = bx.get_param(0);
                let est = bx.get_param(1);
                let dc = bx.get_param(3);
                if pliron_cfg::env_is("PLIRON_SEH_DECLINE", "1") {
                    bx.ret(bx.const_uint(i32t, 0));
                }
                if pliron_cfg::env_is("PLIRON_SEH_TRACE", "1") {
                    {
                        let two = bx.const_uint(i32t, 2);
                        let ch = bx.alloca(rustc_abi::Size::from_bytes(4), rustc_abi::Align::ONE);
                        bx.store(bx.const_uint(i32t, 62), ch, rustc_abi::Align::ONE);
                        bx.call_sym("_write", i32t, &[two, ch, one_u32]);
                    }
                }
                let decline = bx.append_sibling_block("decline");
                let fla = bx.inbounds_ptradd(rec, bx.const_uint(isz, 4));
                let fl = bx.load(i32t, fla, a1);
                let m = bx.and(fl, bx.const_uint(i32t, 0x26));
                let isunw = bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntNE, m, bx.const_uint(i32t, 0));
                let search = bx.append_sibling_block("search");
                bx.cond_br(isunw, decline, search);
                bx.switch_to_block(search);
                let cd = bx.load(i32t, rec, a1);
                let ismsc =
                    bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntEQ, cd, bx.const_uint(i32t, 0xE06D7363u64));
                let body = bx.append_sibling_block("body");
                bx.cond_br(ismsc, body, decline);
                bx.switch_to_block(body);
                let pcp = bx.inbounds_ptradd(dc, bx.const_uint(isz, 0));
                let pcload = bx.load(isz, pcp, a1);
                let bpp = bx.inbounds_ptradd(dc, bx.const_uint(isz, 8));
                let base = bx.load(isz, bpp, a1);
                let pc = bx.sub(pcload, base);
                let hdp = bx.inbounds_ptradd(dc, bx.const_uint(isz, 56));
                let hd = bx.load(isz, hdp, a1);
                // loop vars in allocas: remaining count, record cursor
                let nv = bx.alloca(rustc_abi::Size::from_bytes(4), rustc_abi::Align::EIGHT);
                let pv = bx.alloca(rustc_abi::Size::from_bytes(8), rustc_abi::Align::EIGHT);
                let n0 = bx.load(i32t, hd, a1);
                bx.store(n0, nv, a1);
                let p0 = bx.inbounds_ptradd(hd, bx.const_uint(isz, 4));
                bx.store(p0, pv, a1);
                let scan = bx.append_sibling_block("scan");
                bx.br(scan);
                bx.switch_to_block(scan);
                let n = bx.load(i32t, nv, a1);
                let done = bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntEQ, n, bx.const_uint(i32t, 0));
                let go = bx.append_sibling_block("go");
                bx.cond_br(done, decline, go);
                bx.switch_to_block(go);
                let p = bx.load(ptr, pv, a1);
                let b32v = bx.load(i32t, p, a1);
                let b64 = bx.zext(b32v, isz);
                let ep = bx.inbounds_ptradd(p, bx.const_uint(isz, 4));
                let e32v = bx.load(i32t, ep, a1);
                let e64 = bx.zext(e32v, isz);
                let lo = bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntULE, b64, pc);
                let hi = bx.icmp(rustc_codegen_ssa::common::IntPredicate::IntULT, pc, e64);
                let inr = bx.and(lo, hi);
                let hit = bx.append_sibling_block("hit");
                let next = bx.append_sibling_block("next");
                bx.cond_br(inr, hit, next);
                bx.switch_to_block(hit);
                let x1 = bx.inbounds_ptradd(rec, bx.const_uint(isz, 40));
                let exn = bx.load(ptr, x1, a1);
                let x2 = bx.inbounds_ptradd(rec, bx.const_uint(isz, 48));
                let ti = bx.load(isz, x2, a1);
                let tls = cx.sym_addr("__pliron_eh");
                let buf = bx.inbounds_ptradd(tls, bx.const_uint(isz, 16));
                for o in [0u64, 8, 16] {
                    let s = bx.inbounds_ptradd(exn, bx.const_uint(isz, o));
                    let v = bx.load(isz, s, a1);
                    let d = bx.inbounds_ptradd(buf, bx.const_uint(isz, o));
                    bx.store(v, d, a1);
                }
                let tio = pliron_clif_lower::eh::SEH_TI as u64;
                for (o, v) in [(8u64, buf), (tio, ti)] {
                    let d = bx.inbounds_ptradd(tls, bx.const_uint(isz, o));
                    bx.store(v, d, a1);
                }
                let tp = bx.inbounds_ptradd(p, bx.const_uint(isz, 8));
                let t32 = bx.load(i32t, tp, a1);
                let t64 = bx.zext(t32, isz);
                let tip = bx.add(base, t64);
                let ctxp = bx.inbounds_ptradd(dc, bx.const_uint(isz, 40));
                let ctx = bx.load(ptr, ctxp, a1);
                let histp = bx.inbounds_ptradd(dc, bx.const_uint(isz, 64));
                let hist = bx.load(ptr, histp, a1);
                if pliron_cfg::env_is("PLIRON_SEH_TRACE", "1") {
                    {
                        let two = bx.const_uint(i32t, 2);
                        let ch = bx.alloca(rustc_abi::Size::from_bytes(8), rustc_abi::Align::ONE);
                        bx.store(bx.const_uint(i32t, 72), ch, rustc_abi::Align::ONE);
                        bx.call_sym("_write", i32t, &[two, ch, one_u32]);
                        let eight = bx.const_uint(i32t, 8);
                        bx.store(tip, ch, rustc_abi::Align::ONE);
                        bx.call_sym("_write", i32t, &[two, ch, eight]);
                        bx.store(est, ch, rustc_abi::Align::ONE);
                        bx.call_sym("_write", i32t, &[two, ch, eight]);
                    }
                }
                bx.call_sym("RtlUnwindEx", cx.type_void(), &[est, tip, rec, buf, ctx, hist]);
                bx.ret(bx.const_uint(i32t, 1));
                bx.switch_to_block(next);
                let np = bx.inbounds_ptradd(p, bx.const_uint(isz, 12));
                bx.store(np, pv, a1);
                let n1 = bx.sub(n, bx.const_uint(i32t, 1));
                bx.store(n1, nv, a1);
                bx.br(scan);
                bx.switch_to_block(decline);
                if pliron_cfg::env_is("PLIRON_SEH_TRACE", "1") {
                    {
                        let two = bx.const_uint(i32t, 2);
                        let ch = bx.alloca(rustc_abi::Size::from_bytes(4), rustc_abi::Align::ONE);
                        bx.store(bx.const_uint(i32t, 46), ch, rustc_abi::Align::ONE);
                        bx.call_sym("_write", i32t, &[two, ch, one_u32]);
                    }
                }
                bx.ret(bx.const_uint(i32t, 1));
            }
        }
        if cgupool::enabled(tcx) {
            // The allocator shim is created ahead of every CGU, so its
            // store ordinal is 0 — the same position its `share_facts`
            // call holds on the serial path.
            let pending = cgupool::submit(
                module_name.to_string(),
                cx.pctx.into_inner(),
                cx.st.into_inner(),
                cx.module,
                &tcx.sess.prof,
                tcx.sess,
                Vec::new(),
            );
            return PlironModule {
                obj: Vec::new(),
                ir: String::new(),
                asm: String::new(),
                lto_ir: None,
                pending: Some(pending),
            };
        }
        finish_module(cx, module_name)
    }

    fn compile_codegen_unit(
        &self,
        tcx: TyCtxt<'_>,
        cgu_name: Symbol,
        bitcode_needed: bool,
    ) -> (ModuleCodegen<PlironModule>, u64) {
        let start = std::time::Instant::now();
        let dep_node = tcx.codegen_unit(cgu_name).codegen_dep_node(tcx);
        pliron_cfg::mark(&format!("define+ {cgu_name}"));
        let (module, _) = tcx.dep_graph.with_task(
            dep_node,
            tcx,
            || module_codegen(tcx, cgu_name, bitcode_needed),
            Some(rustc_middle::dep_graph::hash_result),
        );
        pliron_cfg::mark(&format!("define- {cgu_name}"));
        (module, start.elapsed().as_nanos() as u64)
    }
}

/// Measurement-only: CPU time consumed by the calling thread itself, in ms.
/// Unlike wall-clock `Instant`, descheduling under machine load does not
/// count, so per-phase numbers stay meaningful on a busy host. Falls back to
/// wall time where thread CPU clocks are unavailable.
pub(crate) fn thread_cpu_ms() -> f64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn clock_gettime(clk: i32, ts: *mut [i64; 2]) -> i32;
        }
        const CLOCK_THREAD_CPUTIME_ID: i32 = 16; // macOS <time.h>
        let mut ts = [0i64; 2];
        if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return ts[0] as f64 * 1e3 + ts[1] as f64 / 1e6;
        }
    }
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn clock_gettime(clk: i32, ts: *mut [i64; 2]) -> i32;
        }
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        let mut ts = [0i64; 2];
        if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return ts[0] as f64 * 1e3 + ts[1] as f64 / 1e6;
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1e3
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        0.0
    }
}

/// Number of backend-internal sub-CGU chunks to split a single-CGU crate into
/// under `PLIRON_CHUNK=1` (default-off). Returns `None` when disabled or
/// ineligible (see `docs/history/2026-12-21-chunked-partitioning-design.md`).
fn chunk_count<'tcx>(
    tcx: TyCtxt<'tcx>,
    cgu: &rustc_middle::mono::CodegenUnit<'tcx>,
    bitcode_needed: bool,
) -> Option<usize> {
    if !pliron_cfg::env_is("PLIRON_CHUNK", "1") {
        return None;
    }
    let sess = tcx.sess;
    if sess.opts.optimize == OptLevel::No
        || sess.opts.incremental.is_some()
        || sess.target.is_like_wasm
        || env_set("PLIRON_HOT")
        || devirt::enabled()
        || bitcode_needed
        || sess.lto() == rustc_session::config::Lto::Fat
        || sess.opts.debuginfo != rustc_session::config::DebugInfo::None
        || env_get("PLIRON_OPT_FNS").is_some()
        || env_get("PLIRON_OPT_BISECT").is_some()
        || env_get("PLIRON_PGO").is_some()
        || env_get("PLIRON_PGO_USE").is_some()
        || cgu.is_code_coverage_dead_code_cgu()
        || tcx.collect_and_partition_mono_items(()).codegen_units.len() != 1
        || lto::partial_link_cmd(sess, true).is_err()
    {
        return None;
    }
    let nitems = cgu.items().len();
    let min_items: usize = env_get("PLIRON_CHUNK_MIN_ITEMS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(4096);
    if nitems < min_items {
        return None;
    }
    let max_k: usize = env_get("PLIRON_CHUNK_MAX")
        .and_then(|s| s.parse().ok())
        .unwrap_or(24)
        .max(2);
    let k = env_get("PLIRON_CHUNK_K")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| nitems.div_ceil(1024).clamp(2, max_k))
        .clamp(2, max_k);
    Some(k)
}

/// Finish one chunk synchronously with prefix `xfacts`
/// (`ord = cgupool::CHUNK_ORD0 + chunk_idx`),
/// dropping its `Context` right after phase A (`PLIRON_LOWERFREE`).
fn finish_module_chunk(cx: CodegenCx<'_>, name: &str, ord: u32) -> PlironModule {
    let cfg = cgupool::CrateCfg::new(cx.tcx);
    let mut ctx = cx.pctx.into_inner();
    let mut st = cx.st.into_inner();
    let staged = cfg.optimize && cfg.xfacts;
    // The CGU tier (`cgucache.rs`): a stored output, or what to skip.
    let mut cc = match cgupool::cc_serial_begin(&ctx, &st, cx.module, name, &cfg, staged, ord) {
        cgupool::CcStart::Done(f) => return PlironModule::of(f),
        cgupool::CcStart::Run(cc) => cc,
    };
    let mut adopted: Option<Vec<u8>> = None;
    let (ir, lto_ir) = cgupool::finish_pre_with(
        &mut ctx,
        &mut st,
        cx.module,
        name,
        &cfg,
        cc.as_mut().and_then(|c| c.take_lto_ir()),
    );
    let iropt = if cfg.optimize {
        let _siro = tracing::info_span!(target: "pliron::phase", "iropt").entered();
        let _pgiro = cx.tcx.sess.prof.generic_activity("pliron_iropt");
        let t = std::time::Instant::now();
        if cfg.xfacts {
            let facts = match &cc {
                Some(c) => c.facts_mode(ord),
                None => cgupool::FactsMode::Publish(ord),
            };
            cgupool::iropt_head(&mut ctx, &mut st, &cx.tcx.sess.prof, name, &cfg, facts);
            if let Some(c) = cc.as_mut()
                && let Some(f) = c.after_head(&ctx, &st, name, ord)
            {
                return PlironModule::of(f);
            }
            if env_is("PLIRON_IRCOMPACT", "1") {
                ctx.compact_ir_pools();
            }
            // Earlier chunks only: not the allocator shim's ordinal 0
            // (`cgupool::CHUNK_ORD0`). Under the CGU tier the adopt returns
            // the digest of what it read, for key B's to be held against.
            let a = cgupool::Adopt { lo: cgupool::CHUNK_ORD0, ord, all: false, digest: cc.is_some() };
            adopted = cgupool::iropt_tail(&mut ctx, &mut st, &cx.tcx.sess.prof, name, &cfg, Some(a));
        } else {
            cgupool::iropt_head(
                &mut ctx,
                &mut st,
                &cx.tcx.sess.prof,
                name,
                &cfg,
                cgupool::FactsMode::Skip,
            );
            if env_is("PLIRON_IRCOMPACT", "1") {
                ctx.compact_ir_pools();
            }
            cgupool::iropt_tail(&mut ctx, &mut st, &cx.tcx.sess.prof, name, &cfg, None);
        }
        t.elapsed()
    } else {
        std::time::Duration::ZERO
    };
    let host = RustcHost {
        sess: cx.tcx.sess,
        prof: Arc::new(RustcProf(cx.tcx.sess.prof.clone())),
    };
    let mut ctx_opt = Some(ctx);
    let fin = cgupool::finish_b(
        lower::CtxSlot::Own(&mut ctx_opt),
        &mut st,
        cx.module,
        name,
        &cfg,
        &host,
        ir,
        lto_ir,
        iropt,
    );
    if let Some(c) = cc {
        c.finish(name, &fin, adopted.as_deref());
    }
    PlironModule::of(fin)
}

/// Locate `llvm-objcopy` (preferring the sysroot's bundled tool, falling back
/// to `llvm-objcopy` / `objcopy` on `PATH`) for localizing chunk-bridge symbols.
fn find_objcopy(tcx: TyCtxt<'_>) -> Option<PathBuf> {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    for root in tcx.sess.opts.sysroot.all_paths() {
        let rustlib = root.join("lib").join("rustlib");
        if let Ok(entries) = std::fs::read_dir(&rustlib) {
            for entry in entries.flatten() {
                let cand = entry
                    .path()
                    .join("bin")
                    .join(format!("llvm-objcopy{exe}"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    for name in ["llvm-objcopy", "objcopy"] {
        if let Ok(st) = std::process::Command::new(name)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            && st.success()
        {
            return Some(PathBuf::from(name));
        }
    }
    None
}

/// Partition an oversized single-CGU crate into `k` affinity-clustered chunks
/// before `CodegenCx::new` / `define`, compile each chunk sequentially with
/// prefix `xfacts`, write each chunk object to a temp file so neither IR nor
/// object bytes accumulate, and relocatable-link them into one `PlironModule`.
fn module_codegen_chunked<'tcx>(
    tcx: TyCtxt<'tcx>,
    cgu_name: Symbol,
    cgu: &rustc_middle::mono::CodegenUnit<'tcx>,
    k: usize,
) -> Option<ModuleCodegen<PlironModule>> {
    let objcopy = if !env_is("PLIRON_CHUNK_ALLROOTS", "0") {
        find_objcopy(tcx)
    } else {
        None
    };
    let items = cgu.items_in_deterministic_order(tcx);
    let plan = repart::chunk_plan(tcx, cgu_name.as_str(), items, k, objcopy.is_some())?;
    let order = plan.slot_order();
    let (moved, movable, copies, homes, home_copies) = plan.stats();
    let loc_syms = plan.localize_syms();
    if pliron_cfg::tracing_on() {
        tracing::info!(
            target: "pliron::stats",
            "chunk {cgu_name}: k={k} allroots={} moved={moved}/{movable} copies={copies} homes={homes} home_copies={home_copies} localize={}",
            objcopy.is_some(),
            loc_syms.len()
        );
    }
    let tmp_dir = std::env::temp_dir().join(format!(
        "pliron-chunk-{}-{}",
        std::process::id(),
        cgu_name.as_str().replace(['/', '\\', '.'], "_")
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create pliron chunk temp dir");

    pliron_ir_opt::state::reset_facts();
    let mut obj_paths: Vec<PathBuf> = Vec::with_capacity(order.len());
    let mut ir_all = String::new();
    let emit_ir = tcx
        .sess
        .opts
        .output_types
        .contains_key(&OutputType::LlvmAssembly)
        || env_set("PLIRON_DUMP");

    for (ci, slot_name) in order.iter().enumerate() {
        let slot_items = plan.slot_items(slot_name);
        if slot_items.is_empty() && ci > 0 {
            continue;
        }
        let m = build_one_module(
            tcx,
            cgu,
            slot_name,
            slot_items.to_vec(),
            Some((&plan, ci)),
            false,
        );
        if emit_ir {
            ir_all.push_str(&m.ir);
        }
        let path = tmp_dir.join(format!("chunk-{ci:03}.o"));
        std::fs::write(&path, &m.obj).expect("write chunk object");
        obj_paths.push(path);
    }

    let merged_path = tmp_dir.join("merged.o");
    let mut cmd = lto::partial_link_cmd(tcx.sess, true).expect("partial_link_cmd");
    cmd.arg("-o").arg(&merged_path);
    for p in &obj_paths {
        cmd.arg(p);
    }
    let status = cmd.status().expect("spawn relocatable linker for chunks");
    assert!(status.success(), "relocatable link of chunked CGU {cgu_name} failed: {status}");
    let final_obj_path = if let Some(ref tool) = objcopy
        && !loc_syms.is_empty()
    {
        let prefix = if tcx.sess.target.is_like_darwin { "_" } else { "" };
        let list_path = tmp_dir.join("localize.txt");
        let mut text = String::new();
        for s in loc_syms {
            text.push_str(prefix);
            text.push_str(s);
            text.push('\n');
        }
        std::fs::write(&list_path, &text).expect("write localize symbol list");
        let loc_path = tmp_dir.join("merged-loc.o");
        let st = std::process::Command::new(tool)
            .arg(format!("--localize-symbols={}", list_path.display()))
            .arg(&merged_path)
            .arg(&loc_path)
            .status()
            .expect("spawn objcopy to localize chunk symbols");
        assert!(st.success(), "objcopy localize-symbols failed for {cgu_name}: {st}");
        loc_path
    } else {
        merged_path
    };
    let merged = std::fs::read(&final_obj_path).expect("read merged chunk object");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Some(ModuleCodegen::new_regular(
        cgu_name.to_string(),
        PlironModule {
            obj: merged,
            ir: ir_all,
            asm: String::new(),
            lto_ir: None,
            pending: None,
        },
    ))
}

// r[impl front.cgu.order]
fn module_codegen(
    tcx: TyCtxt<'_>,
    cgu_name: Symbol,
    bitcode_needed: bool,
) -> ModuleCodegen<PlironModule> {
    let cgu = tcx.codegen_unit(cgu_name);
    if let Some(k) = chunk_count(tcx, cgu, bitcode_needed)
        && let Some(m) = module_codegen_chunked(tcx, cgu_name, cgu, k)
    {
        return m;
    }
    let mono_items = repart::items(tcx, cgu);
    repart::dump(tcx);
    let m = build_one_module(tcx, cgu, cgu_name.as_str(), mono_items, None, bitcode_needed);
    ModuleCodegen::new_regular(cgu_name.to_string(), m)
}

fn build_one_module<'tcx>(
    tcx: TyCtxt<'tcx>,
    cgu: &rustc_middle::mono::CodegenUnit<'tcx>,
    cgu_name: &str,
    mono_items: Vec<(rustc_middle::mono::MonoItem<'tcx>, rustc_middle::mono::MonoItemData)>,
    chunk: Option<(&repart::Plan<'tcx>, usize)>,
    bitcode_needed: bool,
) -> PlironModule {
    let tmod = std::time::Instant::now();
    let _smod = tracing::info_span!(target: "pliron::module", "module", cgu = %cgu_name).entered();
    let _pgmod = tcx
        .sess
        .prof
        .generic_activity_with_arg("pliron_module", cgu_name);
    // Measurement-only phase timers (PLIRON_MODGEN_FILE rows): thread CPU
    // time, noise-free under machine load. A handful of clock reads per CGU.
    let tphase = thread_cpu_ms();
    let mut cx = CodegenCx::new(tcx, cgu_name, Some(mono_items.len()));
    let ms_cxnew = thread_cpu_ms() - tphase;
    cx.st.borrow_mut().cgu = cgu_name.to_string();
    // rustc wants "bitcode" in this CGU's object (an rlib a later -Clto
    // link may read, `-Clinker-plugin-lto`, ...): embed our LTO payload.
    cx.st.borrow_mut().lto_payload = bitcode_needed.then(lto::embedded_payload);
    cx.st.borrow_mut().xcgufn_kill = env_is("PLIRON_XCGUFN_KILL", "1");
    cx.st.borrow_mut().deadunopt_on = pass_enabled("PLIRON_DEADUNOPT");
    cx.st.borrow_mut().spec_skip_copies =
        tcx.sess.target.is_like_wasm && !pliron_cfg::env_is("PLIRON_SPEC_COPIES", "1");
    cx.st.borrow_mut().deadfree = env_is("PLIRON_DEADFREE", "1");
    cx.st.borrow_mut().earlydead =
        pass_enabled("PLIRON_EARLYDEAD") && env_get("PLIRON_OPT_FNS").is_none();
    // `PLIRON_HOT_LAYOUT=1`: the crate's type-layout table, for the
    // hot-reload loader's patch check.
    if chunk.is_none_or(|(_, ci)| ci == 0) {
        let t = hot_layout::asm(tcx);
        if !t.is_empty() {
            cx.st.borrow_mut().asm.push_str(&t);
        }
    }
    let mut extra = if tcx.sess.opts.optimize != OptLevel::No
        && pass_enabled("PLIRON_XCGU")
        && !crate::env_set("PLIRON_HOT")
        && !repart::active(tcx)
        && chunk.is_none()
    {
        xcgu_share::copies(tcx, cgu)
    } else {
        Vec::new()
    };
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "xcgu {cgu_name}: {} local copies", extra.len())
        };
    }
    // `PLIRON_XCGU_HOME=1`: degraded copies only; `=all`: every copy;
    // `=mono`: shared `inlined` mono items (rustc's "CGU-private copies")
    // keep one owner definition and import it elsewhere. Native only:
    // wasm's copies feed the waffle inliner and link through
    // pliron-wasm-ld, untested here.
    let home_mode = env_get("PLIRON_XCGU_HOME")
        .filter(|_| !extra.is_empty() && !tcx.sess.target.is_like_wasm);
    let mono_home = (env_get("PLIRON_XCGU_HOME") == Some("mono")
        || repart::active(tcx)
        || chunk.is_some())
        && !tcx.sess.target.is_like_wasm;
    // `=skip`: don't make degraded copies whose home is linkable at all, so
    // the inliner never inlines a body whose callees are calls here and the
    // home definition (callees local) is called instead. Dropping a copy can
    // degrade another, so iterate. Measured worse overall (codegen-plan.md).
    if home_mode == Some("skip") {
        loop {
            let set: rustc_hash::FxHashSet<_> = extra.iter().copied().collect();
            let before = extra.len();
            extra.retain(|&i| {
                !(xcgu::home_linkable(tcx).contains(tcx.symbol_name(i).name)
                    && xcgu::degraded(tcx, i, cgu, &set))
            });
            if extra.len() == before {
                break;
            }
        }
    }
    let home_mode = home_mode.map(|m| if m == "skip" { "1" } else { m });
    let extra_set: rustc_hash::FxHashSet<_> =
        if home_mode.is_some() { extra.iter().copied().collect() } else { Default::default() };
    let ms_xcgu = thread_cpu_ms() - tphase - ms_cxnew;
    let tphase = thread_cpu_ms();
    for &inst in &extra {
        let sym = tcx.symbol_name(inst).name;
        // `=mono` adds inlined-mono conversion on top of `=all` copy
        // conversion: `inlined_home` covers items whose home is a shared
        // `inlined` mono item, `home_linkable` the single-home ones.
        if let Some(m) = home_mode
            && (m == "all" || m == "mono"
                || m == "1" && xcgu::degraded(tcx, inst, cgu, &extra_set))
            && (xcgu::home_linkable(tcx).contains(sym)
                || (m == "mono"
                    && xcgu::inlined_home(tcx)
                        .get(sym)
                        .is_some_and(|owner| owner != cgu_name)))
        {
            cx.st
                .borrow_mut()
                .xcgu_home
                .insert(sym.to_string());
        }
        // Rustc's `used` lists don't cover copy-to-copy calls, so these
        // bodies can end up with zero `direct_callee`-resolvable callers
        // while still being referenced at lowering — keep them off
        // `dead_fns` (see `State::xcgu_copies`). `xcgu_extra` keeps the
        // `promoted` flip off this copy's own decl (`predefine_fn`).
        cx.st
            .borrow_mut()
            .xcgu_copies
            .insert(tcx.symbol_name(inst).name.to_string());
        cx.st
            .borrow_mut()
            .xcgu_extra
            .insert(tcx.symbol_name(inst).name.to_string());
        cx.st
            .borrow_mut()
            .xcgu_made
            .insert(tcx.symbol_name(inst).name.to_string());
        rustc_middle::mono::MonoItem::Fn(inst).predefine::<Builder<'_, '_>>(
            &mut cx,
            cgu_name,
            rustc_attr_ir::Linkage::Internal,
            rustc_middle::mono::Visibility::Default,
        );
    }
    let ms_predef_extra = thread_cpu_ms() - tphase;
    let tphase = thread_cpu_ms();
    // `PLIRON_XCRATE_BODY` (opt-in): `available_externally` equivalents —
    // `cross_crate_inlinable` + `is_mir_available` external call callees
    // materialize as `Internal` bodies so the IR inliner scores them per
    // site; `inline::xcrate_erased` erases every one back to an `Import`
    // after inlining (the upstream crate exports the real symbol).
    let xcrate = if xcrate::on(tcx) {
        let roots: Vec<rustc_middle::ty::Instance<'_>> = mono_items
            .iter()
            .filter_map(|&(m, _)| match m {
                rustc_middle::mono::MonoItem::Fn(i) => Some(i),
                _ => None,
            })
            .chain(extra.iter().copied())
            .collect();
        let mut have: rustc_hash::FxHashSet<String> = roots
            .iter()
            .map(|i| tcx.symbol_name(*i).name.to_string())
            .collect();
        let xs = xcrate::collect(tcx, &roots, &mut have);
        for &inst in &xs {
            cx.st
                .borrow_mut()
                .xcrate_body
                .insert(tcx.symbol_name(inst).name.to_string());
            rustc_middle::mono::MonoItem::Fn(inst).predefine::<Builder<'_, '_>>(
                &mut cx,
                cgu_name,
                rustc_attr_ir::Linkage::Internal,
                rustc_middle::mono::Visibility::Default,
            );
        }
        xs
    } else {
        Vec::new()
    };
    let ms_predef_xcrate = thread_cpu_ms() - tphase;
    let tphase = thread_cpu_ms();
    for &(mono_item, data) in &mono_items {
        // `inlined` local-copy and `Internal` instances share the same
        // dangling-call hazard as `extra` copies: xcgu copies elsewhere
        // in this CGU can call them through ops `direct_callee` can't
        // resolve, and neither shows up as a caller in `call_counts`.
        if data.inlined || data.linkage == rustc_attr_ir::Linkage::Internal {
            if let rustc_middle::mono::MonoItem::Fn(inst) = mono_item {
                let sym = tcx.symbol_name(inst).name.to_string();
                cx.st.borrow_mut().xcgu_copies.insert(sym.clone());
                // Non-owner copies may go back to an import of the owner's
                // definition after inlining (`xcgu_home`). In the legacy path
                // `xcgu_extra` also suppresses the predefine-time promotion
                // flip; in repart/chunk mode the plan wrote final linkage already
                // and these sets are only copy-role metadata for the IR passes.
                let nonowner_copy = if let Some((plan, _)) = chunk {
                    plan.is_home_copy(cgu_name, sym.as_str())
                } else if repart::active(tcx) {
                    repart::home_copy(tcx, cgu_name, sym.as_str())
                } else {
                    mono_home && data.inlined
                        && xcgu::inlined_home(tcx).get(sym.as_str())
                            .is_some_and(|owner| owner != cgu_name)
                };
                if nonowner_copy {
                    cx.st.borrow_mut().xcgu_extra.insert(sym.clone());
                    cx.st.borrow_mut().xcgu_home.insert(sym.clone());
                } else if let Some(alias_opt) = xdedup::candidate(cgu_name, sym.as_str()) {
                    cx.st.borrow_mut().xdedup_cands.insert(sym, alias_opt);
                }
            }
        }
        mono_item.predefine::<Builder<'_, '_>>(
            &mut cx,
            cgu_name,
            data.linkage,
            data.visibility,
        );
    }
    let ms_predef_mono = thread_cpu_ms() - tphase;
    let tphase = thread_cpu_ms();
    let _sdef = tracing::info_span!(target: "pliron::phase", "define").entered();
    let _pgdef = tcx.sess.prof.generic_activity("pliron_define");
    for &(mono_item, data) in &mono_items {
        mono_item.define::<Builder<'_, '_>>(&mut cx, cgu_name, data);
    }
    let ms_define_mono = thread_cpu_ms() - tphase;
    let tphase = thread_cpu_ms();
    // `PLIRON_XCGU_SHARE` parallel mode: syms whose templates built fine
    // but whose replication is deferred to this CGU's cgupool worker, in
    // `extra` order.
    let mut share_repl: Vec<String> = Vec::new();
    for &inst in &extra {
        // `PLIRON_XCGU_SHARE`: replicate the body out of the crate-wide
        // template instead of constructing fresh, when shareable — in the
        // cgupool worker when the pool is live, right here otherwise.
        if xcgu_share::maybe_define(tcx, &mut cx, inst, &mut share_repl) {
            continue;
        }
        let data = rustc_middle::mono::MonoItemData {
            inlined: true,
            linkage: rustc_attr_ir::Linkage::Internal,
            visibility: rustc_middle::mono::Visibility::Default,
            size_estimate: 0,
        };
        rustc_middle::mono::MonoItem::Fn(inst).define::<Builder<'_, '_>>(
            &mut cx,
            cgu_name,
            data,
        );
        if let Some(w) = crate::env_get("PLIRON_STATS_XCGU")
            && rustc_middle::ty::print::with_no_trimmed_paths!(inst.to_string())
                .contains(&w)
            && pliron_cfg::tracing_on()
        {
            let sym = tcx.symbol_name(inst).name;
            let st = cx.st.borrow();
            let f = st.funcs.get(sym);
            tracing::info!(target: "pliron::stats", "xcgu def {} -> {sym}: linkage={:?} body={}",
                rustc_middle::ty::print::with_no_trimmed_paths!(inst.to_string()),
                f.map(|f| f.linkage),
                f.is_some_and(|f| has_body(&*cx.pctx.borrow(), f.op)),
            );
        }
    }
    // Imported cross-crate bodies define exactly like `extra` copies.
    for &inst in &xcrate {
        let data = rustc_middle::mono::MonoItemData {
            inlined: true,
            linkage: rustc_attr_ir::Linkage::Internal,
            visibility: rustc_middle::mono::Visibility::Default,
            size_estimate: 0,
        };
        rustc_middle::mono::MonoItem::Fn(inst).define::<Builder<'_, '_>>(
            &mut cx,
            cgu_name,
            data,
        );
    }
    // `PLIRON_XCGU_OUTCOME=<path>` (measurement-only): seed each copy's
    // outcome record with its construction size. Ops are counted on the
    // freshly built bodies, before IR-opt.
    if crate::env_get("PLIRON_XCGU_OUTCOME").is_some() && !extra.is_empty() {
        let ctx = cx.pctx.borrow();
        let mut st = cx.st.borrow_mut();
        let rows: Vec<(String, u32, u32)> = extra
            .iter()
            .map(|&inst| {
                let sym = tcx.symbol_name(inst).name;
                let ops0 = st
                    .funcs
                    .get(sym)
                    .map(|f| {
                        pliron_ir_opt::inline::blocks(&ctx, f.op)
                            .into_iter()
                            .map(|b| pliron_ir_opt::inline::ops(&ctx, b).len())
                            .sum::<usize>()
                    })
                    .unwrap_or(0);
                (sym.to_string(), tcx.size_estimate(inst) as u32, ops0 as u32)
            })
            .collect();
        if st.xcgu_out.is_none() {
            st.xcgu_out = Some(Default::default());
        }
        let out = st.xcgu_out.as_ref().unwrap();
        for (sym, mir, ops0) in rows {
            out.borrow_mut().note_define(&sym, mir, ops0);
        }
    }
    // Measurement-only (PLIRON_DUMPPRE=<substr>): print the pre-opt IR of
    // matching functions, exactly as construction/replication left them.
    if let Some(want) = crate::env_get("PLIRON_DUMPPRE") {
        let ctx = cx.pctx.borrow();
        let st = cx.st.borrow();
        for (name, f) in st.funcs.iter() {
            if name.contains(&want) && pliron_ir_opt::has_body(&ctx, f.op) {
                use pliron::printable::Printable;
                eprintln!("==== dumppre {cgu_name} {name} ====\n{}", f.op.deref(&ctx).disp(&ctx));
            }
        }
    }
    if chunk.is_none_or(|(_, ci)| ci == 0) {
        maybe_create_entry_wrapper::<Builder<'_, '_>>(&cx, cgu);
    }
    if field_order::heat_on() {
        let fns = mono_items.iter().filter_map(|&(m, _)| match m {
            rustc_middle::mono::MonoItem::Fn(i) => Some(i),
            _ => None,
        });
        field_order::record_cgu(&cx, cgu_name, fns.chain(extra.iter().copied()));
    }
    drop(_sdef);
    let ms_define = thread_cpu_ms() - tphase;
    let tphase = thread_cpu_ms();
    let (ir_ops, ir_blocks, _) = cx.pctx.borrow().ir_stats();
    let m = if let Some((_, ci)) = chunk {
        finish_module_chunk(cx, cgu_name, cgupool::CHUNK_ORD0 + ci as u32)
    } else if cgupool::enabled(tcx) {
        // Hand the finished pliron module to the worker pool: IR-opt,
        // the facts merge and CLIF lowering all run off the main thread.
        let pending = cgupool::submit(
            cgu_name.to_string(),
            cx.pctx.into_inner(),
            cx.st.into_inner(),
            cx.module,
            &tcx.sess.prof,
            tcx.sess,
            share_repl,
        );
        PlironModule {
            obj: Vec::new(),
            ir: String::new(),
            asm: String::new(),
            lto_ir: None,
            pending: Some(pending),
        }
    } else {
        finish_module(cx, cgu_name)
    };
    pliron_cfg::trace("*modgen*", tmod.elapsed().as_secs_f64() * 1e3, cgu_name);
    // Measurement-only per-phase rows (no-op unless PLIRON_MODGEN_FILE is
    // set). Separate from PLIRON_TRACE_FILE: that one logs every pipeline
    // step (~70MB/compile on syn), and its write overhead would contaminate
    // the phases being measured.
    let ms_submit = thread_cpu_ms() - tphase;
    if let Some(path) = env_get("PLIRON_MODGEN_FILE") {
        use std::io::Write;
        let share_row = if xcgu_share::share_on() {
            format!(" {}", xcgu_share::share_timing_row())
        } else {
            String::new()
        };
        let line = format!(
            "modgen {} cxnew {ms_cxnew:.3} xcgu {ms_xcgu:.3} predefx {ms_predef_extra:.3} predefxc {ms_predef_xcrate:.3} predefm {ms_predef_mono:.3} defmono {ms_define_mono:.3} defx {ms_define:.3} submit {ms_submit:.3} nxc {} nx {} nm {} ops {} blk {}{share_row}\n",
            cgu_name, xcrate.len(), extra.len(), mono_items.len(), ir_ops, ir_blocks
        );
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    m
}

fn wrapper(
    cx: &CodegenCx<'_>,
    from: &str,
    to: Option<&str>,
    types: &[pliron::r#type::TypeHandle],
    output: Option<pliron::r#type::TypeHandle>,
) {
    let ret = output.unwrap_or_else(|| cx.type_void());
    let fty = cx.type_func(types, ret);
    let f = cx.declare_fn_sym(from, fty, Linkage::Export, Exts::default());
    let bb = Builder::append_block(cx, f, "entry");
    let mut bx = Builder::build(cx, bb);
    if let Some(to) = to {
        cx.declare_fn_sym(to, fty, Linkage::Import, Exts::default());
        let args: Vec<_> = (0..types.len()).map(|i| bx.get_param(i)).collect();
        let callee = cx.sym_addr(to);
        let r = bx.call_raw(fty, callee, &args, Exts::default());
        if output.is_some() {
            bx.ret(r)
        } else {
            bx.ret_void()
        }
    } else {
        bx.ret_void();
    }
}

impl WriteBackendMethods for PlironCodegenBackend {
    type Module = PlironModule;
    type TargetMachine = ();
    type ModuleBuffer = PlironBuffer;
    type ThinData = ();

    fn supports_parallel(&self) -> bool {
        // The jobserver-token worker pool schedules `optimize` items;
        // each one runs our queued IR-opt + lowering for whichever CGU
        // is runnable (see `cgupool`).
        true
    }

    fn target_machine_factory(&self, _sess: &Session) -> TargetMachineFactoryFn<Self> {
        Arc::new(|_, _| ())
    }

    fn optimize_and_codegen_fat_lto(
        sess: &Session,
        cgcx: &CodegenContext,
        shared_emitter: &SharedEmitter,
        _tm_factory: TargetMachineFactoryFn<Self>,
        exported_symbols_for_lto: &[String],
        each_linked_rlib_for_lto: &[PathBuf],
        modules: Vec<FatLtoInput<Self>>,
    ) -> CompiledModule {
        lto::fat(
            sess,
            cgcx,
            shared_emitter,
            exported_symbols_for_lto,
            each_linked_rlib_for_lto,
            modules,
        )
    }

    // r[impl par.facts.thin-claim]
    fn run_thin_lto(
        _sess: &Session,
        _cgcx: &CodegenContext,
        _incr_comp_session: Option<&IncrCompSession>,
        _exported_symbols_for_lto: &[String],
        each_linked_rlib_for_lto: &[PathBuf],
        modules: Vec<ThinLtoInput<Self>>,
    ) -> (Vec<ThinModule<Self>>, Vec<rustc_codegen_ssa::CachedModuleCodegen>) {
        // Only thin-local, as the two-phase facts barrier
        // (`PLIRON_XFACTS_ALL`): each module goes through unchanged, and
        // `optimize_and_codegen_thin` runs its held stage B.
        if !each_linked_rlib_for_lto.is_empty() {
            _sess.dcx().fatal("cross-crate ThinLTO is not supported by the pliron backend (PLIRON_XFACTS_ALL only uses thin-local LTO)");
        }
        let mut bufs = Vec::new();
        let mut names = Vec::new();
        for m in modules {
            match m {
                ThinLtoInput::Red { name, path: _, buffer } => {
                    names.push(std::ffi::CString::new(name).expect("module name"));
                    bufs.push(buffer);
                }
                ThinLtoInput::Green { .. } => _sess.dcx().fatal(
                    "PLIRON_XFACTS_ALL does not support incremental thin-local LTO (reused modules)",
                ),
            }
        }
        let shared = Arc::new(rustc_codegen_ssa::back::lto::ThinShared { data: (), modules: bufs, module_names: names });
        let n = shared.modules.len();
        ((0..n).map(|idx| ThinModule { shared: shared.clone(), idx }).collect(), Vec::new())
    }

    fn optimize(
        _cgcx: &CodegenContext,
        prof: &SelfProfilerRef,
        shared_emitter: &SharedEmitter,
        module: &mut ModuleCodegen<PlironModule>,
        _config: &ModuleConfig,
    ) {
        let Some(key) = module.module_llvm.pending.take() else {
            return;
        };
        let fin = if cgupool::holding() {
            // Two-phase facts: stop after publish; the thin step finishes.
            // The allocator shim is codegened outside the LTO barrier (and
            // optimized before any CGU), so it finishes here, on prefix
            // facts.
            match cgupool::run_until_published(key, prof, shared_emitter) {
                Some(f) => f,
                None if module.kind == rustc_codegen_ssa::ModuleKind::Allocator => {
                    cgupool::finish_held(key, false, prof, shared_emitter)
                }
                None => {
                    module.module_llvm.pending = Some(key);
                    return;
                }
            }
        } else {
            match cgupool::run_until_or_defer(key, prof, shared_emitter) {
                Some(f) => f,
                None => {
                    module.module_llvm.pending = Some(key);
                    return;
                }
            }
        };
        module.module_llvm.obj = fin.obj;
        module.module_llvm.ir = fin.ir;
        module.module_llvm.asm = fin.asm;
        module.module_llvm.lto_ir = fin.lto_ir;
    }

    fn optimize_and_codegen_thin(
        cgcx: &CodegenContext,
        prof: &SelfProfilerRef,
        shared_emitter: &SharedEmitter,
        _tm_factory: TargetMachineFactoryFn<Self>,
        thin: ThinModule<Self>,
    ) -> CompiledModule {
        use rustc_codegen_ssa::back::lto::SerializedModule;
        let data = match &thin.shared.modules[thin.idx] {
            SerializedModule::Local(b) => b.0.as_slice(),
            _ => unreachable!("thin-local LTO hands back only this crate's own modules"),
        };
        let module = if let Some(key) = pending_key(data) {
            let fin = cgupool::finish_held(key, true, prof, shared_emitter);
            PlironModule { obj: fin.obj, ir: fin.ir, asm: fin.asm, lto_ir: fin.lto_ir, pending: None }
        } else {
            // Finished outright (not a pool participant): its object.
            let p = lto::LtoPayload::decode(data).expect("thin-local module payload");
            let obj = p.objects.into_iter().next().map(|o| o.bytes).unwrap_or_default();
            PlironModule { obj, ir: String::new(), asm: String::new(), lto_ir: p.ir, pending: None }
        };
        if pliron_cfg::env_set("PLIRON_THIN_DEBUG") {
            eprintln!("thin: {} held={} obj={}B", thin.name(), pending_key(data).is_some(), module.obj.len());
        }
        let m = ModuleCodegen::new_regular(thin.name(), module);
        Self::codegen(cgcx, prof, shared_emitter, m, &cgcx.module_config)
    }

    // r[impl front.emit]
    fn codegen(
        cgcx: &CodegenContext,
        prof: &SelfProfilerRef,
        shared_emitter: &SharedEmitter,
        module: ModuleCodegen<PlironModule>,
        config: &ModuleConfig,
    ) -> CompiledModule {
        let outs = &cgcx.output_filenames;
        let emit_obj = config.emit_obj != EmitObj::None;
        let mut module = module;
        // A module still pending: either held for the two-phase barrier
        // (rustc skipped the thin step) or deferred because a prerequisite
        // CGU had not been submitted yet when `optimize` ran.
        if let Some(key) = module.module_llvm.pending.take() {
            if cgupool::holding() {
                let fin = cgupool::finish_held(key, false, prof, shared_emitter);
                module.module_llvm.obj = fin.obj;
                module.module_llvm.ir = fin.ir;
                module.module_llvm.asm = fin.asm;
                module.module_llvm.lto_ir = fin.lto_ir;
            } else {
                let obj_path =
                    emit_obj.then(|| outs.temp_path_for_cgu(OutputType::Object, &module.name));
                let ir_path = config.emit_ir.then(|| {
                    outs.temp_path_for_cgu(OutputType::LlvmAssembly, &module.name)
                });
                match cgupool::take_done_or_defer(key, obj_path.clone(), ir_path.clone()) {
                    Some(fin) => {
                        module.module_llvm.obj = fin.obj;
                        module.module_llvm.ir = fin.ir;
                        module.module_llvm.asm = fin.asm;
                        module.module_llvm.lto_ir = fin.lto_ir;
                    }
                    None => {
                        return CompiledModule {
                            name: module.name,
                            kind: module.kind,
                            object: obj_path,
                            global_asm_object: None,
                            dwarf_object: None,
                            bytecode: None,
                            assembly: None,
                            llvm_ir: ir_path,
                        };
                    }
                }
            }
        }
        let object = if emit_obj {
            let path = outs.temp_path_for_cgu(OutputType::Object, &module.name);
            let m = &module.module_llvm;
            std::fs::write(&path, &m.obj).expect("write object");
            Some(path)
        } else {
            None
        };
        let llvm_ir = if config.emit_ir {
            let path = outs.temp_path_for_cgu(OutputType::LlvmAssembly, &module.name);
            std::fs::write(&path, &module.module_llvm.ir).expect("write ir");
            Some(path)
        } else {
            None
        };
        CompiledModule {
            name: module.name,
            kind: module.kind,
            object,
            global_asm_object: None,
            dwarf_object: None,
            bytecode: None,
            assembly: None,
            llvm_ir,
        }
    }

    fn serialize_module(module: PlironModule, _is_thin: bool) -> PlironBuffer {
        // Two-phase facts: a module held after publish travels as its key.
        if let Some(key) = module.pending {
            let mut b = PENDING_MAGIC.to_vec();
            b.extend(key.to_le_bytes());
            return PlironBuffer(b);
        }
        // Pre-LTO module files (incremental + -Clto): the object by value + IR.
        PlironBuffer(
            lto::LtoPayload::with_ir(
                vec![lto::LtoObject {
                    name: String::new(),
                    bytes: module.obj,
                }],
                module.lto_ir,
            )
            .encode(),
        )
    }
}

/// Entry point loaded by `-Zcodegen-backend=path/to/librustc_codegen_pliron.so`.
// r[impl front.entry]
#[unsafe(no_mangle)]
pub fn __rustc_codegen_backend() -> Box<dyn CodegenBackend> {
    Box::new(PlironCodegenBackend)
}
