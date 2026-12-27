//! Cross-CGU parallelism for the deferred pipeline.
//!
//! `compile_codegen_unit` runs on the main thread (it is TyCtxt-bound)
//! and stops after the mono-item `define`s: each CGU's pliron
//! `Context`+`State` — plain `Send` data — is queued here as a job.
//! `WriteBackendMethods::optimize`, running on rustc's jobserver-token
//! worker threads, pulls whatever job is runnable until *its own*
//! module's output exists, so workers never sit blocked on unscheduled
//! work — a parked continuation's prerequisites are always
//! already-submitted jobs, by construction of the ordinals.
//!
//! The only cross-CGU edge is the xfacts merge
//! (`State::facts_publish`/`facts_adopt`): a CGU's post-publish tail
//! parks until every lower-ordained participant has published. Ordinals
//! follow submission order, which is also the order serial codegen runs
//! `share_facts`, so each CGU adopts exactly the facts serial codegen
//! gives it — objects stay byte-identical to the serial path.
//!
//! Off switches: `PLIRON_CGUPAR=0`, `PLIRON_OPT_BISECT` (the bisect
//! counter must number pass applications deterministically) and
//! `--jobs-frontend` (pre-compiled CGUs scramble submission order) all
//! fall back to running `finish_module` inline on the main thread.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use cranelift_codegen::isa::TargetIsa;
use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::printable::Printable;
use pliron::r#type::{TypeHandle, Typed, TypedHandle};
use pliron_llvm::ops::{FuncOp, UndefOp};
use pliron_llvm::types::{FuncType, PointerType, VoidType};
use rustc_codegen_ssa::back::write::SharedEmitter;
use rustc_data_structures::profiling::SelfProfilerRef;
use rustc_errors::DiagCtxt;
use rustc_middle::ty::TyCtxt;
use rustc_session::config::OptLevel;
use rustc_session::Session;
use rustc_span::fatal_error::FatalErrorMarker;

use crate::context::{Exts, FuncInfo, State};
use crate::pt;
use crate::{abi, callgvn, constload, domcheck, guardelim, h2s, inline, instcombine, lutcorr, RustcProf};
use crate::{env_get, env_is, env_set, wasm};
use crate::{lower, memcpyopt, nnret, nocapture, nounwind, nowrite, pass_enabled, pgo, phisimp, ptrfwd, sccp};
use crate::{retarg, spec, sroa, willreturn, xoridem};

/// The pliron half of a `CodegenCx`: everything `finish_module` needs
/// once the rustc-side work is done. `Send` across the job boundary.
pub(crate) struct Parts {
    pub ctx: Context,
    pub st: State,
    pub module: Ptr<Operation>,
}

/// `Session`-derived facts the deferred pipeline needs, captured once
/// per `codegen_crate` on the main thread (`Session` is not `Sync`).
pub(crate) struct CrateCfg {
    /// `opts.optimize != No` — the IR-opt pipeline runs at all.
    pub optimize: bool,
    /// This crate participates in the xfacts merge (`PLIRON_XFACTS`).
    pub xfacts: bool,
    /// The passes' view of rustc's target (`src/target.rs`); every CGU's
    /// `State::target` is the same value.
    pub target: crate::target::Target,
    /// `panic_strategy() == Unwind` — lowering needs the EH paths.
    pub unwind: bool,
    /// Emit unwind tables (`.eh_frame`/`__eh_frame`/`.pdata`): true when
    /// `unwind` is active, rustc's `must_emit_unwind_tables()` demands them
    /// (`-Cforce-unwind-tables`, `default_uwtable`, `requires_uwtable`), or
    /// `PLIRON_OMIT_EH` is off.
    pub emit_eh: bool,
    /// COFF+unwind: emulated EH makes `nounwind` load-bearing in lower.
    pub coff_eh: bool,
    /// `--emit llvm-asm` or `PLIRON_DUMP`: keep the pre-opt IR text.
    pub emit_ir: bool,
    /// `PLIRON_HOT` names this crate: jumpthread runs in the CLIF passes.
    pub hot: bool,
    pub isa: Option<Arc<dyn TargetIsa>>,
    pub wasm_features: Vec<String>,
    pub sse42: bool,
    pub fmt: pgo::ObjFmt,
    /// Indirect-call promotion (`PLIRON_DEVIRT` in a profile build).
    pub icp: Option<crate::devirt::IcpCfg>,
    /// Building with `-Clto` (fat LTO): keep serialized pre-iropt IR on `Finished`.
    pub fat_lto: bool,
}

impl CrateCfg {
    pub fn new(tcx: TyCtxt<'_>) -> Self {
        let sess = tcx.sess;
        let wasm = sess.target.arch == rustc_target::spec::Arch::Wasm32;
        let opt = sess.opts.optimize;
        let optimize = opt != OptLevel::No;
        let unwind = sess.panic_strategy() == rustc_target::spec::PanicStrategy::Unwind;
        let emit_eh =
            unwind || sess.must_emit_unwind_tables() || !env_is("PLIRON_OMIT_EH", "1");
        let binary_format = sess.target.options.binary_format;
        let fmt = match binary_format {
            rustc_target::spec::BinaryFormat::MachO => pgo::ObjFmt::MachO,
            rustc_target::spec::BinaryFormat::Coff => pgo::ObjFmt::Coff,
            rustc_target::spec::BinaryFormat::Wasm => pgo::ObjFmt::Wasm,
            _ => pgo::ObjFmt::Elf,
        };
        let emit_ir = sess
            .opts
            .output_types
            .contains_key(&rustc_session::output::OutputType::LlvmAssembly)
            || env_set("PLIRON_DUMP");
        let tailcalls = tcx.features().enabled(rustc_span::sym::explicit_tail_calls)
            || env_set("PLIRON_TAILCALL");
        if wasm && env_get("PLIRON_WASM_CLIF") == Some("0") {
            sess.dcx().warn(
                "PLIRON_WASM_CLIF=0 ignored: the dialect -> waffle path was \
                 removed; wasm always uses the CLIF pipeline",
            );
        }
        crate::cgucache::init(sess);
        CrateCfg {
            optimize,
            // Correctness guard, unconditional: under `-Cincremental` rustc
            // reuses a CGU's object when its own dep-graph inputs are
            // unchanged, but the facts it adopted from other CGUs' bodies
            // (nounwind, nowrite, nocapture, ...) are not dep-graph inputs:
            // a reused object could keep a fact about a callee that has
            // changed since. The merge also parked a stage-B job on the
            // ordinals of reused CGUs, which never submit (a hang, stanza
            // `incrxfacts`).
            xfacts: pass_enabled("PLIRON_XFACTS") && sess.opts.incremental.is_none(),
            target: crate::target::of(sess),
            unwind,
            emit_eh,
            coff_eh: binary_format == rustc_target::spec::BinaryFormat::Coff && unwind,
            emit_ir,
            hot: env_get("PLIRON_HOT")
                .is_some_and(|c| c == tcx.crate_name(rustc_span::def_id::LOCAL_CRATE).as_str()),
            isa: if wasm {
                None
            } else {
                Some(crate::build_isa(sess, tailcalls, emit_eh))
            },
            wasm_features: if wasm {
                wasm::target_features(&sess.target, &sess.opts)
            } else {
                Vec::new()
            },
            sse42: sess
                .rust_target_features
                .contains(&rustc_span::Symbol::intern("sse4.2")),
            fmt,
            icp: crate::devirt::IcpCfg::new(tcx),
            fat_lto: sess.lto() == rustc_session::config::Lto::Fat,
        }
    }

    /// Construct a `CrateCfg` directly from a `Session` for the merged fat-LTO
    /// module (which runs after `TyCtxt` is gone).
    pub fn for_lto(sess: &Session, tailcalls: bool) -> Self {
        let wasm = sess.target.arch == rustc_target::spec::Arch::Wasm32;
        let optimize = sess.opts.optimize != OptLevel::No;
        let unwind = sess.panic_strategy() == rustc_target::spec::PanicStrategy::Unwind;
        let emit_eh =
            unwind || sess.must_emit_unwind_tables() || !env_is("PLIRON_OMIT_EH", "1");
        let binary_format = sess.target.options.binary_format;
        let fmt = match binary_format {
            rustc_target::spec::BinaryFormat::MachO => pgo::ObjFmt::MachO,
            rustc_target::spec::BinaryFormat::Coff => pgo::ObjFmt::Coff,
            rustc_target::spec::BinaryFormat::Wasm => pgo::ObjFmt::Wasm,
            _ => pgo::ObjFmt::Elf,
        };
        let emit_ir = sess
            .opts
            .output_types
            .contains_key(&rustc_session::output::OutputType::LlvmAssembly)
            || env_set("PLIRON_DUMP");
        CrateCfg {
            optimize,
            xfacts: false,
            target: crate::target::of(sess),
            unwind,
            emit_eh,
            coff_eh: binary_format == rustc_target::spec::BinaryFormat::Coff && unwind,
            emit_ir,
            hot: false,
            isa: if wasm {
                None
            } else {
                Some(crate::build_isa(sess, tailcalls || env_set("PLIRON_TAILCALL"), emit_eh))
            },
            wasm_features: Vec::new(),
            sse42: sess
                .rust_target_features
                .contains(&rustc_span::Symbol::intern("sse4.2")),
            fmt,
            icp: None,
            fat_lto: false,
        }
    }
}

/// `lower::Host` on a worker: no `Session` — the profiler is the only
/// live rustc handle; user-facing fatals travel as [`HostFatal`] panics
/// and are relayed to the shared emitter by `run_until`.
struct WorkerHost {
    prof: Arc<RustcProf>,
    sse42: bool,
}

/// Panic payload for a clean (non-ICE) `Host::fatal` raised inside a job.
struct HostFatal(String);

impl lower::Host for WorkerHost {
    fn prof(&self) -> Arc<dyn lower::Prof> {
        self.prof.clone()
    }
    fn fatal(&self, msg: String) -> ! {
        std::panic::panic_any(HostFatal(msg))
    }
    fn sse42(&self) -> bool {
        self.sse42
    }
}

/// What a finished job hands back to its `PlironModule`.
pub(crate) struct Finished {
    pub obj: Vec<u8>,
    pub ir: String,
    pub asm: String,
    pub lto_ir: Option<Vec<u8>>,
}

/// xfacts behavior at the merge point in [`iropt_head`].
pub(crate) enum FactsMode {
    /// This compile does not merge facts at all.
    Skip,
    /// Publish only — the adopt half waits for the ordinal prefix.
    Publish(u32),
}

enum Step {
    /// iropt head through facts-publish; parks afterwards.
    A,
    /// adopt + iropt tail + emit; runs once the ordinal prefix published.
    B,
    /// Non-participant: the whole finish in one go, never parks.
    Whole,
}

struct Job {
    /// Dense id per submitted module — `done` results are keyed on it.
    key: u32,
    /// Participant ordinal (prefix sequencing); `u32::MAX` when `Whole`.
    ord: u32,
    name: String,
    cfg: Arc<CrateCfg>,
    parts: Parts,
    step: Step,
    ir: String,
    lto_ir: Option<Vec<u8>>,
    /// Stage-B wait set: participant ordinals this CGU must see
    /// published before adopting facts — the ords that own a symbol it
    /// declares without a body (see `Store::owners`). Under
    /// `PLIRON_XNEED=0` it is the full ordinal prefix, the old cover
    /// semantics. Empty for `Whole` jobs.
    needs: Vec<u32>,
    /// Two-phase facts (`hold`): stage B adopts from every participant.
    adopt_all: bool,
    /// Wall time spent in iropt stages A+B — the `*iropt*` timing row.
    /// Parked time between publish and adopt does not count.
    iropt: std::time::Duration,
    /// `PLIRON_CGU_MEMCAP` growth estimate: the Context's reserved bytes
    /// at submit, in MiB — close to the extra a running job adds on top
    /// of the pre-inline footprint (post-inline ops ≈ 2×). Approximate
    /// by design: emit/regalloc transients ride on top.
    est_mib: u64,
    /// The Context's op count at submit (`PLIRON_CGU_IOPS`/`_AOPS`).
    ops: u64,
    /// `PLIRON_XCGU_SHARE` parallel replication: syms whose copy bodies
    /// modgen left as predeclared shells, in `extra`-list order. The
    /// worker replicates them out of the crate-wide template context
    /// before `finish_pre` (see xcgu_share.rs). Empty when sharing is
    /// off, forced serial, or this CGU has no shared copies.
    share_repl: Vec<String>,
    /// The CGU tier's state for this job (`cgucache.rs`), from stage A on.
    cc: Option<CcJob>,
}

/// A job's CGU-tier state between its stages.
struct CcJob {
    /// Key A.
    a: [u8; 32],
    /// Encoded LTO IR computed while hashing key A (reused on a miss).
    lto_ir: Option<Vec<u8>>,
    /// Entry A, when one was found.
    hit: Option<crate::cgucache::EntryA>,
    /// Stage A ran nothing: its facts were published from `hit`, and
    /// `parts` is still the CGU as submitted.
    skipped: bool,
    /// The keys stage B's adopt looks up (`State::adopt_queries`).
    queries: Vec<(String, String)>,
}

/// Key A for `job` and its entry, or `None` when the CGU is not cached.
fn cc_begin(job: &Job, mode: crate::cgucache::Mode) -> Option<CcJob> {
    use crate::cgucache;
    if !cgucache::on() {
        return None;
    }
    if matches!(mode, cgucache::Mode::Staged) && holding() {
        cgucache::BYPASSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        cgucache::note("cgucache-bypass xfacts-all", &job.name);
        return None;
    }
    match cgucache::key_a(&job.parts.ctx, &job.parts.st, job.parts.module, &job.name, &job.cfg, mode) {
        Ok(ka) => {
            let hit = match mode {
                cgucache::Mode::Staged => cgucache::get_a(&ka.hash),
                cgucache::Mode::Whole => None,
            };
            Some(CcJob {
                a: ka.hash,
                lto_ir: ka.lto_ir,
                hit,
                skipped: false,
                queries: Vec::new(),
            })
        }
        Err(why) => {
            cgucache::BYPASSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            cgucache::note(&format!("cgucache-bypass {why}"), &job.name);
            None
        }
    }
}

enum RunOut {
    /// The job produced a module.
    Done { key: u32, out: Finished },
    /// Stage A completed: published under `job.ord`, stage B pending.
    Published { job: Job },
}

/// Deferred output path registered by `WriteBackendMethods::codegen` when
/// `optimize` returned without blocking on an unsubmitted prerequisite CGU.
struct DeferredOut {
    key: u32,
    obj_path: Option<PathBuf>,
    ir_path: Option<PathBuf>,
}

#[derive(Default)]
struct Store {
    next_key: u32,
    /// Deterministic participant ordinal per CGU name (allocator shim = 0,
    /// regular CGUs = 1..=N in `collect_and_partition_mono_items` order),
    /// populated by `begin(tcx)` so parallel-frontend scheduling
    /// (`compile_first_CGU_batch`) never changes `xfacts` ordinals or adoption.
    ord_by_name: rustc_hash::FxHashMap<String, u32>,
    /// Total regular CGUs in `collect_and_partition_mono_items`.
    total_cgus: u32,
    /// Participant ordinals that have called `submit` (or serial publish).
    submitted: rustc_hash::FxHashSet<u32>,
    ready: VecDeque<Job>,
    /// Stage-B jobs keyed by participant ordinal, waiting on `needs`.
    parked: BTreeMap<u32, Job>,
    /// Participant ordinals that have published.
    published: rustc_hash::FxHashSet<u32>,
    /// Outputs whose Stage-B completion was deferred until `join_codegen`.
    deferred: Vec<DeferredOut>,
    /// Serial mode (`!cgupool::enabled`): `finish_deferred` drains serially
    /// in ascending `ord` order on the main thread (keeps `PLIRON_OPT_BISECT`
    /// deterministic and spawns no worker threads).
    serial_defer: bool,
    /// Incremental compilation enabled (`-Cincremental`): avoid deferring
    /// writes past `codegen` in case rustc copies `.o` to the cache early.
    incr: bool,
    /// Symbol -> ords of CGUs that submitted a body for it. A stage-B's
    /// fact adoption only reads entries for its own bodiless decls, so
    /// it need only wait on those owners — the full prefix is a
    /// superset (`PLIRON_XNEED=0` restores it). Filled at `submit`,
    /// which is ord-ordered, so an adopting CGU always sees every
    /// owner below its own ordinal.
    owners: rustc_hash::FxHashMap<String, Vec<u32>>,
    done: rustc_hash::FxHashMap<u32, Result<Finished, Box<dyn std::any::Any + Send>>>,
    /// Two-phase facts (`PLIRON_XFACTS_ALL=1` under rustc's thin-local
    /// LTO): a published job waits here, keyed by its `done` key, instead
    /// of parking on lower ordinals. `optimize` returns with the module
    /// still pending; rustc runs `run_thin_lto` only after every module's
    /// `optimize`, so by `finish_held` every CGU has published and the
    /// adopt set is the same however the workers were scheduled. No
    /// worker ever waits on the barrier — rustc's coordinator owns it.
    hold: bool,
    held: rustc_hash::FxHashMap<u32, Job>,
    /// Per-crate cfg captured by `begin` (shared with parallel-frontend workers).
    cfg: Option<Arc<CrateCfg>>,
    /// Jobs submitted and not yet done (`PLIRON_CGU_INFLIGHT`).
    inflight: u32,
    /// CGUs whose first step (A or Whole) has started and that are not
    /// done yet (`PLIRON_CGU_ACAP`).
    started: u32,
    /// Ordinals a parked stage-B job waits on (`PLIRON_CGU_MEMCAP`
    /// exemption — see `admissible`).
    needed: rustc_hash::FxHashSet<u32>,
    /// Σ `Job::est_mib` over started-not-done jobs (`PLIRON_CGU_MEMCAP`).
    started_mib: u64,
    /// Σ `Job::ops` over submitted-not-done jobs (`PLIRON_CGU_IOPS`).
    inflight_ops: u64,
    /// Σ `Job::ops` over started-not-done jobs (`PLIRON_CGU_AOPS`).
    started_ops: u64,
}

/// `PLIRON_CGU_ACAP=N`: at most N CGUs between the start of their first
/// step and done. Unlike `PLIRON_CGU_INFLIGHT` the main thread keeps
/// defining (rustc's serial front half stays off the critical path) and
/// only the IR growth of stage A (the inliner) waits; a worker with no
/// admissible job lends itself to the shared fn pool. Stage A starts in
/// ordinal order, so the started set is closed downwards and its stage-B
/// waits are always satisfiable: no deadlock. Off while holding for the
/// two-phase barrier. Scheduling only (docs/determinism.md R3).
/// Default 8 via `pliron_cfg::DEFAULT_VALUES`; `=0` disables.
// r[impl par.pool.throttle]
fn acap() -> u32 {
    static C: LazyLock<u32> = LazyLock::new(|| {
        pliron_cfg::env_get("PLIRON_CGU_ACAP").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    *C
}

/// `PLIRON_CGU_AOPS=<ops>` (opt-in, measured in
/// docs/history/2026-12-21-compile-mem-fix.md): `PLIRON_CGU_ACAP` weighed by
/// size. A stage-A job starts only while the CGUs started and not done hold
/// at most this many ops (counted at submit) with it, or when none is
/// started. Scheduling only (docs/determinism.md R3); an ordinal a parked
/// stage-B job waits on is exempt, as for `ACAP`. `=0` (default) off.
fn aops_cap() -> u64 {
    static C: LazyLock<u64> = LazyLock::new(|| {
        pliron_cfg::env_get("PLIRON_CGU_AOPS").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    *C
}

/// `PLIRON_CGU_IOPS=<ops>` (opt-in, same doc): `PLIRON_CGU_INFLIGHT` weighed
/// by size. The main thread parks in `submit` while the CGUs submitted and
/// not done would hold more than this many ops with the new one, unless
/// none is in flight. Same exemptions as `INFLIGHT`. `=0` (default) off.
fn iops_cap() -> u64 {
    static C: LazyLock<u64> = LazyLock::new(|| {
        pliron_cfg::env_get("PLIRON_CGU_IOPS").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    *C
}

impl Store {
    fn admissible(&self, j: &Job) -> bool {
        let cap = acap();
        // Exempt ordinals that a parked stage-B job waits on: under
        // interleaved / parallel frontend submission higher ordinals can
        // start stage A before lower ones arrive, so `started` is no longer
        // guaranteed downward-closed.
        if !(cap == 0
            || self.hold
            || matches!(j.step, Step::B)
            || self.started < cap
            || self.needed.contains(&j.ord))
        {
            return false;
        }
        let aops = aops_cap();
        if aops > 0
            && !self.hold
            && matches!(j.step, Step::A | Step::Whole)
            && self.started > 0
            && self.started_ops + j.ops > aops
            && !self.needed.contains(&j.ord)
        {
            return false;
        }
        // `PLIRON_CGU_MEMCAP`: don't start a job whose predicted peak —
        // current footprint plus the committed growth of jobs already
        // running plus this job's own estimate — would cross the cap.
        // Reactive footprint checks alone can't bound the peak: several
        // jobs admitted at a low footprint amplify together (post-inline
        // ops ≈ 2×), so admission charges each running job's *remaining*
        // growth (`est_mib`, ~raw ctx size) against the cap. Exemptions
        // keep it deadlock-free: an ord a parked stage-B job waits on
        // must run or the parked Contexts themselves hold the memory that
        // keeps it out; `started == 0` is the floor (one live job can't
        // shrink).
        if matches!(j.step, Step::A | Step::Whole)
            && let Some(cap) = memcap_mib()
            && pliron_cfg::footprint_mib() + self.started_mib + j.est_mib > cap
        {
            return self.started == 0 || self.needed.contains(&j.ord);
        }
        true
    }

    fn has_runnable(&self) -> bool {
        self.ready.iter().any(|j| self.admissible(j))
    }

    /// True if any parked stage-B job is waiting on a participant ordinal
    /// that has not even been submitted by the frontend yet.
    fn has_unsubmitted_wait(&self) -> bool {
        self.parked
            .values()
            .any(|p| p.needs.iter().any(|&o| !self.submitted.contains(&o)))
    }

    /// Mark any CGU ordinal in `1..=total_cgus` that rustc never submitted
    /// (e.g., skipped empty/reused CGU) as published so parked jobs release.
    fn mark_unsubmitted_published(&mut self) {
        for o in 1..=self.total_cgus {
            if !self.submitted.contains(&o) {
                self.published.insert(o);
            }
        }
        release_parked(self);
    }

    /// Prefer any admissible `Step::B` (frees a `started` slot and drops a
    /// Context immediately); otherwise pick the lowest-`ord` admissible job
    /// to keep `started` as close to downward-closed as possible.
    fn pop_runnable(&mut self) -> Option<Job> {
        let mut best: Option<(usize, bool, u32)> = None;
        for (i, j) in self.ready.iter().enumerate() {
            if !self.admissible(j) {
                continue;
            }
            let is_b = matches!(j.step, Step::B);
            let better = match best {
                None => true,
                Some((_, best_b, best_ord)) => {
                    (is_b && !best_b) || (is_b == best_b && j.ord < best_ord)
                }
            };
            if better {
                best = Some((i, is_b, j.ord));
                if is_b {
                    break;
                }
            }
        }
        let (i, _, _) = best?;
        let j = self.ready.remove(i)?;
        if !matches!(j.step, Step::B) {
            self.started += 1;
            self.started_mib += j.est_mib;
            self.started_ops += j.ops;
        }
        Some(j)
    }
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);
static CV: Condvar = Condvar::new();

/// Poison-tolerant STORE lock: a panic that escapes while a guard is
/// held must not turn every later lock into a panic of its own — that
/// stalls the whole pool into a deadlock with no diagnostic. The pool's
/// mutations are all transactional field swaps, so continuing on a
/// poisoned guard is safe; a real corruption still fails downstream.
fn store_lock() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Poison-tolerant condvar wait, same reasoning.
fn cv_wait(g: std::sync::MutexGuard<'static, Store>) -> std::sync::MutexGuard<'static, Store> {
    CV.wait(g).unwrap_or_else(|e| e.into_inner())
}

/// Surface a pooled job's panic to rustc's work loop. `FatalError`
/// payloads pass through; anything else becomes a `FatalError` — the
/// panic already printed through the panic hook and `errors.err`
/// already recorded the diagnostic, and rustc's `spawn_work` maps a
/// `FatalError` payload to `WorkerFatalError` so the coordinator aborts
/// codegen cleanly. Resuming an arbitrary payload instead lands the
/// coordinator in `bug!("worker thread panicked")` — an ICE emit on the
/// coordinator thread that can deadlock against the main thread's own
/// concurrent diagnostic emit (emitter-lock/stderr-lock cycle).
fn propagate_worker_panic(p: Box<dyn std::any::Any + Send>) -> ! {
    if p.is::<FatalErrorMarker>() {
        std::panic::resume_unwind(p);
    }
    // `resume_unwind` (not `panic_any`): it re-throws without invoking
    // the panic hook — the hook holds `stderr().lock()` across the whole
    // ICE report, and every hook execution on a worker thread is another
    // shot at the emitter-lock/stderr-lock cycle against the main
    // thread's concurrent emit. The payload swap keeps rustc's
    // `WorkerFatalError` handling: a plain abort, no coordinator `bug!`.
    std::panic::resume_unwind(Box::new(FatalErrorMarker))
}

/// Whether this compile defers CGU finishing to the worker pool. Opt-bisect's
/// global counter must keep a deterministic serial order of operations, so it
/// takes the serial path instead.
///
/// `nightly-2026-12-19` ships with `jobs.frontend = JobsMode::Parallel(N)`
/// (`N > 1`) by default (`compile_first_CGU_batch`). `Store::cfg` holds the
/// crate cfg under `STORE`, and `Store::ord_by_name` pre-assigns each CGU's
/// `xfacts` ordinal from `collect_and_partition_mono_items` in `begin(tcx)`,
/// so parallel-frontend submission order cannot affect results.
// r[impl par.pool.serial]
pub(crate) fn enabled(_tcx: TyCtxt<'_>) -> bool {
    pass_enabled("PLIRON_CGUPAR") && pliron_cfg::bisect_limit().is_none()
}

/// Called once at the top of `codegen_crate`: captures the crate-level
/// cfg, pre-assigns deterministic CGU ordinals, and clears the facts table
/// and any leftovers from a previous compile.
// r[impl par.det.fresh]
pub(crate) fn begin(tcx: TyCtxt<'_>) {
    begin_inner(tcx, false);
}

/// Serial-mode counterpart to [`begin`]: populates deterministic `ord_by_name`
/// without enabling worker threads.
pub(crate) fn begin_serial(tcx: TyCtxt<'_>) {
    begin_inner(tcx, true);
}

/// Assign deterministic 1-based participant ordinals matching rustc's
/// zig-zag CGU submission order (`0, N-1, 1, N-2, ...`).
///
/// `collect_and_partition_mono_items` orders CGUs descending by size, while
/// `rustc_codegen_ssa` interleaves front and back when submitting them to
/// `compile_codegen_unit`. Sequential ordinals (`1..=N`) put the highest
/// ordinal (`N`) on submission #1 or #2, which makes `may_unblock` bypass
/// `PLIRON_CGU_INFLIGHT` and parks `ord=N` waiting on `{1..N-1}` (bypassing
/// `PLIRON_CGU_ACAP` via `needed` and spiking `syn` by +339 MiB).
/// Zig-zag ordinals remain a pure deterministic function of the partition
/// list (preserving `pardet`/`cacheident` byte-identity under all schedules)
/// while letting CGUs publish and release in near-ordinal order.
fn assign_zigzag_ordinals(
    names: Vec<String>,
) -> rustc_hash::FxHashMap<String, u32> {
    let n = names.len();
    let mut slots: Vec<Option<String>> = names.into_iter().map(Some).collect();
    let mut out = rustc_hash::FxHashMap::with_capacity_and_hasher(n, Default::default());
    let (mut lo, mut hi) = (0usize, n);
    let mut ord = 1u32;
    while lo < hi {
        if let Some(s) = slots[lo].take() {
            out.insert(s, ord);
        }
        ord += 1;
        lo += 1;
        if lo < hi {
            hi -= 1;
            if let Some(s) = slots[hi].take() {
                out.insert(s, ord);
            }
            ord += 1;
        }
    }
    out
}

fn begin_inner(tcx: TyCtxt<'_>, serial_defer: bool) {
    let cfg = Arc::new(CrateCfg::new(tcx));
    let cgus = tcx.collect_and_partition_mono_items(()).codegen_units;
    let total_cgus = cgus.len() as u32;
    let ord_by_name = assign_zigzag_ordinals(
        cgus.iter().map(|cgu| cgu.name().as_str().to_string()).collect(),
    );
    pliron_ir_opt::state::reset_facts();
    crate::xdedup::begin(tcx, &ord_by_name);
    *store_lock() = Store {
        hold: !serial_defer && two_phase(tcx),
        cfg: Some(cfg),
        ord_by_name,
        total_cgus,
        serial_defer,
        incr: tcx.sess.opts.incremental.is_some(),
        ..Store::default()
    };
}

/// Look up the deterministic ordinal for `name` (allocator shim = 0).
pub(crate) fn ord_of(name: &str) -> u32 {
    store_lock().ord_by_name.get(name).copied().unwrap_or(0)
}

/// On the serial path (`!cgupool::enabled`), after `finish_pre` and
/// `iropt_head(..., FactsMode::Publish(ord))`: mark `ord` published, and if
/// every lower participant ordinal has already published return `Ok((ctx, st))`
/// so the caller finishes inline. Otherwise park Stage B in `STORE` and return
/// `Err(key)` so `join_codegen` drains it in ascending `ord` order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn serial_publish_or_defer(
    name: String,
    ord: u32,
    ctx: Context,
    st: State,
    module: Ptr<Operation>,
    ir: String,
    lto_ir: Option<Vec<u8>>,
    iropt: std::time::Duration,
) -> Result<(Context, State, String, Option<Vec<u8>>), u32> {
    let mut g = store_lock();
    g.submitted.insert(ord);
    g.published.insert(ord);
    // Wake any parked higher-ordinal CGUs whose last missing predecessor just
    // published — otherwise `opt` threads waiting in `run_until_or_defer` see
    // `has_unsubmitted_wait() == false` with an empty `ready` queue and sleep
    // forever (e.g. `PLIRON_CGUPAR=0 -Ccodegen-units=16` on `tests/xcguhome`).
    release_parked(&mut g);
    CV.notify_all();
    let min_ord = if g.submitted.contains(&0) { 0 } else { 1 };
    let all_lower_pub = (min_ord..ord).all(|k| g.published.contains(&k));
    if all_lower_pub || g.incr {
        return Ok((ctx, st, ir, lto_ir));
    }
    let cfg = g.cfg.clone().expect("cgupool::begin_serial must run first");
    let key = g.next_key;
    g.next_key += 1;
    let needs: Vec<u32> = (min_ord..ord).collect();
    g.parked.insert(
        ord,
        Job {
            key,
            ord,
            name,
            cfg,
            parts: Parts { ctx, st, module },
            step: Step::B,
            ir,
            lto_ir,
            needs,
            adopt_all: false,
            iropt,
            est_mib: 0,
            ops: 0,
            share_repl: Vec::new(),
            cc: None,
        },
    );
    Err(key)
}

/// `PLIRON_XFACTS_ALL=1` and rustc chose thin-local LTO for this crate
/// (multi-CGU, optimizing): stage B moves behind the LTO barrier. Not
/// under `-Clinker-plugin-lto`: rustc then skips the thin step, and the
/// held modules reached `codegen` unfinished — cargo passes it to the
/// dependencies of an `lto = true` build (prql, nushell: every rlib got
/// an empty object).
// r[impl par.facts.two-phase]
pub(crate) fn two_phase(tcx: TyCtxt<'_>) -> bool {
    pliron_cfg::env_is("PLIRON_XFACTS_ALL", "1")
        && enabled(tcx)
        && tcx.sess.lto() == rustc_session::config::Lto::ThinLocal
        && !tcx.sess.opts.cg.linker_plugin_lto.enabled()
}

// r[impl par.pool.throttle]
fn inflight_cap() -> u32 {
    pliron_cfg::env_get("PLIRON_CGU_INFLIGHT").and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// `PLIRON_CGU_MEMCAP=<MiB>`: while the process's physical footprint is
/// over the cap, the inflight ceiling collapses to 1 — the main thread
/// parks in `submit` until a worker finishes a CGU (which drops its
/// Context) instead of queueing another unoptimized one — and
/// `admissible` stops starting stage A. The peak is live Contexts, so
/// holding N-1 of them parked (or raw) is the only way down; a footprint
/// already over the cap can't go below one job's worth, so the floor is
/// 1, not 0 (that would deadlock the pool). Scheduling only — output is
/// unaffected (docs/determinism.md). Opt-in.
fn memcap_mib() -> Option<u64> {
    let cap = pliron_cfg::env_get("PLIRON_CGU_MEMCAP").and_then(|v| v.parse::<u64>().ok())?;
    // `footprint_mib` is macOS-only today (0 elsewhere): without a real
    // footprint signal the predictor would just serialize the pool.
    (pliron_cfg::footprint_mib() > 0).then_some(cap)
}

fn memcap_open() -> bool {
    memcap_mib().is_none_or(|cap| pliron_cfg::footprint_mib() <= cap)
}

fn memcap_cap() -> u32 {
    if memcap_open() { u32::MAX } else { 1 }
}

/// Whether this compile holds published jobs for `finish_held`.
pub(crate) fn holding() -> bool {
    store_lock().hold
}

/// Hand a finished-define CGU to the pool; returns the `done` key the
/// owning module waits on in `optimize`.
// r[impl par.pool.ordinal]
pub(crate) fn submit(
    name: String,
    ctx: Context,
    st: State,
    module: Ptr<Operation>,
    prof: &SelfProfilerRef,
    sess: &Session,
    share_repl: Vec<String>,
) -> u32 {
    let mut g = store_lock();
    let cfg = g
        .cfg
        .clone()
        .expect("cgupool::begin must run before submit");
    let participates = cfg.optimize && cfg.xfacts;
    let (ord, step) = if participates {
        // Allocator shim runs synchronously before `compile_first_CGU_batch`
        // and isn't in `codegen_units`, so it always gets ordinal 0.
        let ord = g.ord_by_name.get(&name).copied().unwrap_or(0);
        (ord, Step::A)
    } else {
        (u32::MAX, Step::Whole)
    };
    // `PLIRON_CGU_INFLIGHT=N`: block the main thread while N CGUs are
    // submitted and unfinished. Lowering outruns the workers, so without a
    // cap every CGU's IR is resident at once: syn peaked at 2.4 GB in
    // parallel against 0.8 GB serial (LLVM 0.6 GB; rustc's coordinator
    // throttles its own codegen the same way). Under parallel frontend a
    // higher-ordinal CGU may submit before a lower one; never block an
    // ordinal that can unblock a parked/already-submitted higher ordinal.
    // Not while holding for the two-phase barrier, which needs every CGU
    // published before any finishes.
    // `PLIRON_MTHELP=1`: the inflight cap otherwise turns the main thread's
    // implicit jobserver token into pure condvar idle. While capped, run one
    // ordinary pool unit with the same pop/drop-lock/run discipline as a
    // worker, then re-check; only park when no unit is admissible. The unit is
    // real backend work that had to run anyway, and inventory stays capped
    // because the new CGU is still not submitted while it runs.
    let mthelp = env_is("PLIRON_MTHELP", "1");
    let jops = ctx.ir_stats().0 as u64;
    let iops = iops_cap();
    let capped = |g: &Store, cap: u32| {
        (cap > 0 && g.inflight >= cap) || (iops > 0 && g.inflight > 0 && g.inflight_ops + jops > iops)
    };
    loop {
        let cap = inflight_cap().min(memcap_cap());
        let may_unblock = ord != u32::MAX
            && (g.submitted.iter().any(|&o| o > ord && !g.published.contains(&o))
                || g.has_unsubmitted_wait());
        if !(!g.hold && !may_unblock && capped(&g, cap)) {
            break;
        }
        // Even with `PLIRON_MTHELP=0`, never sleep in `cv_wait` while runnable
        // pool work exists: under `nightly-2026-12-19`'s parallel frontend (or
        // `PLIRON_XFACTS=0` with `INFLIGHT=1`), rustc's coordinator can wait
        // for `submit()` to return before any backend worker drains `ready`,
        // deadlocking unconditionally.
        if mthelp || g.has_runnable() {
            drop(g);
            let worked = help_once_main(prof, sess);
            g = store_lock();
            if worked {
                continue;
            }
            // Re-check after reacquiring: a worker may have finished while the
            // lock was down. If still capped and nothing is runnable, the only
            // useful thing left is the original condvar wait.
            let cap = inflight_cap().min(memcap_cap());
            let may_unblock = ord != u32::MAX
                && (g.submitted.iter().any(|&o| o > ord && !g.published.contains(&o))
                    || g.has_unsubmitted_wait());
            if !(!g.hold && !may_unblock && capped(&g, cap)) {
                break;
            }
            if g.has_runnable() {
                // A publish/release may have landed while the lock was down;
                // its notify can be missed before the wait below. Run another
                // help iteration instead of sleeping past already-runnable work.
                continue;
            }
        }
        g = cv_wait(g);
    }
    g.inflight += 1;
    g.inflight_ops += jops;
    // A stage-A job's live footprint grows well past its raw context:
    // IR-opt amplifies the op count (measured ~2x ops post-inline, plus
    // the operand/link pools) and the arenas hold the high-water mark
    // for the job's whole lifetime. ~4x the reserved bytes tracks the
    // observed per-job growth (50-100MiB on syn, 30-40 on regex-syntax).
    let est_mib = if memcap_mib().is_some() {
        (ctx.approx_bytes() >> 20) * 4
    } else {
        0
    };
    let key = g.next_key;
    g.next_key += 1;
    if ord != u32::MAX {
        g.submitted.insert(ord);
    }
    pliron_cfg::mark(&format!("submit {name} ord={ord} key={key} ir={:?}", ctx.ir_stats()));
    if pliron_cfg::env_set("PLIRON_MEM_MARK") {
        pliron_cfg::mark(&format!("ctxlen-submit {name} {}", ctx.mem_len_report()));
    }
    if pliron_cfg::env_set("PLIRON_MEM_MARK") && key == 0 {
        use std::mem::size_of;
        pliron_cfg::mark(&format!(
            "sizes Operation={} RefCell<Operation>={} BasicBlock={} Value={} Ptr={}",
            size_of::<pliron::operation::Operation>(),
            size_of::<std::cell::RefCell<pliron::operation::Operation>>(),
            size_of::<pliron::basic_block::BasicBlock>(),
            size_of::<pliron::value::Value>(),
            size_of::<Ptr<Operation>>()
        ));
    }
    if ord != u32::MAX && pass_enabled("PLIRON_XNEED") {
        // Same predicate `facts_publish` exports under: emitted bodies
        // only. Owners can only shrink before publish (dead_fns), so
        // this is a superset — a stale entry costs a waiter one publish
        // it did not strictly need, never a missed dependency.
        for (sym, f) in st.funcs.iter() {
            if f.linkage != Linkage::Import && pliron_ir_opt::has_body(&ctx, f.op) {
                g.owners.entry(sym.clone()).or_default().push(ord);
            }
        }
    }
    g.ready.push_back(Job {
        key,
        ord,
        name,
        cfg,
        parts: Parts { ctx, st, module },
        step,
        ir: String::new(),
        lto_ir: None,
        needs: Vec::new(),
        adopt_all: false,
        iropt: std::time::Duration::ZERO,
        est_mib,
        ops: jops,
        share_repl,
        cc: None,
    });
    CV.notify_one();
    key
}

/// Error reporting for a job caught by `step_once`. Worker threads only have
/// the shared emitter; the main thread is inside a TyCtxt-bound compile and
/// can emit through the session directly (the serial path's shape).
enum ErrSink<'a> {
    Worker(&'a SharedEmitter),
    Main(&'a Session),
    Collect(&'a Mutex<Vec<String>>),
}

impl ErrSink<'_> {
    fn err(&self, msg: String) {
        match self {
            ErrSink::Worker(emitter) => emit_err(emitter, msg),
            ErrSink::Main(sess) => {
                sess.dcx().err(msg);
            }
            ErrSink::Collect(out) => {
                out.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
            }
        }
    }
}

/// Pop one runnable job from `ready`, run it on this thread, and fold the
/// outcome back into the store (`done`/`published`/`parked`). Returns `false`
/// when nothing was runnable. Never runs the job while holding `STORE`.
// r[impl par.pool.xneed]
fn step_once_impl(prof: &SelfProfilerRef, errors: ErrSink<'_>) -> bool {
    let mut g = store_lock();
    let Some(job) = g.pop_runnable() else {
        return false;
    };
    let jkey = job.key;
    let jord = job.ord;
    let jest = job.est_mib;
    let jops = job.ops;
    drop(g);
    let r = catch_unwind(AssertUnwindSafe(|| run_job(job, prof)));
    g = store_lock();
    // The diagnostic a failed job wants emitted, deferred until after
    // the lock is dropped: emitting under `g` both orders stderr against
    // STORE and, on a `sess.dcx()` fatal, would unwind mid-recording and
    // strand every waiter on this key.
    let mut post_err = None;
    match r {
        Ok(RunOut::Done { key, out }) => {
            g.done.insert(key, Ok(out));
            g.inflight = g.inflight.saturating_sub(1);
            g.started = g.started.saturating_sub(1);
            g.started_mib = g.started_mib.saturating_sub(jest);
            g.inflight_ops = g.inflight_ops.saturating_sub(jops);
            g.started_ops = g.started_ops.saturating_sub(jops);
            CV.notify_all();
        }
        Ok(RunOut::Published { job }) if g.hold => {
            g.published.insert(job.ord);
            g.held.insert(job.key, job);
        }
        Ok(RunOut::Published { mut job }) => {
            g.published.insert(job.ord);
            // Resolve the stage-B wait set now — `funcs` is final (the
            // job parks until stage-B adopts, nothing mutates it in
            // between). adopt only ever looks up this CGU's bodiless
            // decls, so waiting on the ords that OWN those symbols is
            // equivalent to the full prefix: every ord publishing a
            // queried sym is an owner, so merged `copies` counts and
            // `proven` checks for queried syms are unchanged; ords
            // contributing no queried sym merge nothing an adopt reads.
            let prefix_submitted = (1..job.ord).all(|k| g.submitted.contains(&k));
            let min_ord = if g.submitted.contains(&0) { 0 } else { 1 };
            job.needs = if prefix_submitted && pass_enabled("PLIRON_XNEED") {
                let mut v = Vec::new();
                // A stage A the CGU tier skipped has the pre-pass `funcs`:
                // the stored adopt keys are the post-pass bodiless set.
                let cached: Option<Vec<&str>> =
                    job.cc.as_ref().map(|c| c.queries.iter().map(|q| q.0.as_str()).collect());
                let bodiless: Vec<&str> = match cached {
                    Some(q) => q,
                    None => job
                        .parts
                        .st
                        .funcs
                        .iter()
                        .filter(|(_, f)| !pliron_ir_opt::has_body(&job.parts.ctx, f.op))
                        .map(|(sym, _)| sym.as_str())
                        .collect(),
                };
                for sym in bodiless {
                    if let Some(ords) = g.owners.get(sym) {
                        v.extend(ords.iter().copied().filter(|&o| o < job.ord));
                    }
                }
                v.sort_unstable();
                v.dedup();
                v
            } else {
                (min_ord..job.ord).collect()
            };
            if covered(&g.published, &job.needs) {
                g.ready.push_back(job);
            } else {
                g.needed.extend(job.needs.iter().copied());
                g.parked.insert(job.ord, job);
            }
            release_parked(&mut g);
        }
        Err(p) => {
            let p = match p.downcast::<HostFatal>() {
                Ok(hf) => {
                    post_err = Some(hf.0);
                    Box::new(FatalErrorMarker) as Box<dyn std::any::Any + Send>
                }
                Err(p) => {
                    // No `errors.err` here: the panic hook already printed
                    // the message, and a diagnostic emitted on the main
                    // thread *while the hook's ICE report runs* is the
                    // stderr-lock/emitter-lock ABBA deadlock this all
                    // avoids. rustc aborts the codegen round on the
                    // `Err` alone (WorkerFatalError → "expected abort").
                    p
                }
            };
            g.done.insert(jkey, Err(p));
            g.inflight = g.inflight.saturating_sub(1);
            g.started = g.started.saturating_sub(1);
            g.started_mib = g.started_mib.saturating_sub(jest);
            g.inflight_ops = g.inflight_ops.saturating_sub(jops);
            g.started_ops = g.started_ops.saturating_sub(jops);
            CV.notify_all();
            // A job that never reached publish would stall every
            // higher-ordinal parked job (and the coordinator, which
            // joins workers on abort). Count the ordinal as covered:
            // adopters merge only `by_ord` entries, so a CGU that
            // never published simply contributes no facts — the
            // conservative result, and the compile is dying anyway.
            if jord != u32::MAX {
                g.published.insert(jord);
                release_parked(&mut g);
            }
        }
    }
    CV.notify_all();
    drop(g);
    if let Some(msg) = post_err {
        errors.err(msg);
    }
    true
}

/// Worker-side step: the thread belongs to the backend for its whole life, so
/// a permanent backend-arena binding is correct. Shared by `run_until`'s wait
/// loop and — through `lower`'s `CGU_STEAL` slot — the phase-(B) drain, so a
/// thread parked on either queue can lend its core to the other.
fn step_once(prof: &SelfProfilerRef, emitter: &SharedEmitter) -> bool {
    pliron_cfg::jearena::bind_thread();
    let r = step_once_impl(prof, ErrSink::Worker(emitter));
    pliron_cfg::jearena::purge_epoch();
    r
}

/// Main-thread CGU step while `submit` would otherwise park. `CGU_STEAL` is
/// deliberately not installed here, so a stage-B fnpool drain cannot
/// recursively enter the CGU pool on this thread. The caller scopes the
/// backend-arena binding around the whole help unit.
fn step_once_main(prof: &SelfProfilerRef, sess: &Session) -> bool {
    step_once_impl(prof, ErrSink::Main(sess))
}

/// One main-thread work unit, preferring a whole CGU stage exactly as
/// `run_until` does and falling back to one shared phase-(B) function job.
/// The fallback matters at the inflight cap: with enough jobserver tokens all
/// capped CGUs are already running (so `ready` is empty), while their stage-B
/// lowering has usually filled the fn pool. `steal_fnjob` catches fn panics
/// into the owning CGU's result channel, so it needs neither profiler nor
/// emitter plumbing here; its Cranelift context is a lazily-created TLS reuse
/// slot, not a context the caller must supply.
///
/// `PLIRON_MTHELP_FN=1` (opt-in, scheduling only: output is byte-identical)
/// tries the function job first. A whole stage on the main thread is up to a
/// CGU's `finish_b` (regex-automata: 0.7 s), and the cap usually frees
/// inside it, so the main thread translated the next CGUs that much later;
/// a function job returns to the cap check within milliseconds. A stage
/// still runs when no function job is there, for the deadlock above.
fn help_once_main(prof: &SelfProfilerRef, sess: &Session) -> bool {
    let _arena = pliron_cfg::jearena::bind_scoped();
    let steal = pass_enabled("PLIRON_CGUSTEAL");
    if steal && env_is("PLIRON_MTHELP_FN", "1") {
        return pliron_clif_lower::lower::steal_fnjob() || step_once_main(prof, sess);
    }
    step_once_main(prof, sess) || (steal && pliron_clif_lower::lower::steal_fnjob())
}

/// Two-phase `optimize`: work jobs until module `key` has published
/// (`None`: held for `finish_held`) or finished outright (a
/// non-participant job).
pub(crate) fn run_until_published(
    key: u32,
    prof: &SelfProfilerRef,
    emitter: &SharedEmitter,
) -> Option<Finished> {
    let mut g = store_lock();
    loop {
        if g.held.contains_key(&key) {
            return None;
        }
        if let Some(r) = g.done.remove(&key) {
            return Some(match r {
                Ok(f) => f,
                // Drop the lock before unwinding — resuming under the
                // guard poisons STORE, and every later `lock().unwrap()`
                // panics, stalling the whole pool into a deadlock.
                Err(p) => {
                    drop(g);
                    propagate_worker_panic(p)
                }
            });
        }
        drop(g);
        if step_once(prof, emitter) {
            g = store_lock();
            continue;
        }
        g = store_lock();
        if !g.done.contains_key(&key) && !g.held.contains_key(&key) && !g.has_runnable() {
            g = cv_wait(g);
        }
    }
}

/// Two-phase stage B: run held module `key` (adopting every CGU's facts)
/// and return its output. Called from `optimize_and_codegen_thin`.
/// `all = false` keeps prefix adoption — for a module rustc codegens
/// outside the LTO barrier (the allocator shim, optimized first).
pub(crate) fn finish_held(key: u32, all: bool, prof: &SelfProfilerRef, emitter: &SharedEmitter) -> Finished {
    {
        let mut g = store_lock();
        let mut job = g.held.remove(&key).expect("finish_held: module not held");
        job.adopt_all = all;
        g.ready.push_front(job);
        CV.notify_all();
    }
    run_until(key, prof, emitter)
}

// r[impl par.pool.live]
pub(crate) fn run_until(key: u32, prof: &SelfProfilerRef, emitter: &SharedEmitter) -> Finished {
    // The phase-(B) drain inside `finish_b` parks on its own result
    // channel when the fn pool is momentarily empty — install this
    // thread's `step_once` so it can run another CGU's work instead
    // (see lower::CGU_STEAL). Cleared before returning.
    let sprof = prof.clone();
    let sem = emitter.clone();
    lower::set_cgu_steal(Some(std::rc::Rc::new(move || {
        step_once(&sprof, &sem)
    })));
    let mut g = store_lock();
    let out = loop {
        if let Some(r) = g.done.remove(&key) {
            // Clear before the `resume_unwind` path too — the TLS slot
            // outlives the loop break otherwise.
            lower::set_cgu_steal(None);
            break match r {
                Ok(f) => f,
                // Same: unwinding with `g` alive poisons STORE and every
                // later `lock().unwrap()` panics — the pool's deadlock.
                Err(p) => {
                    drop(g);
                    propagate_worker_panic(p)
                }
            };
        }
        // CGU work first, then the shared fn pool; park only when both
        // are empty. The wait's recheck covers pushes that landed
        // while the lock was down (their notify went to nobody).
        drop(g);
        if step_once(prof, emitter)
            || (pass_enabled("PLIRON_CGUSTEAL")
                && pliron_clif_lower::lower::steal_fnjob())
        {
            g = store_lock();
            continue;
        }
        g = store_lock();
        if !g.done.contains_key(&key) && !g.has_runnable() {
            g = cv_wait(g);
        }
    };
    out
}

/// Same as [`run_until`], except when nothing is runnable and a parked job
/// waits on an unsubmitted CGU it returns `None` immediately instead of
/// holding the caller's cargo jobserver token inside `cv_wait` (which would
/// starve rustc's frontend from submitting the missing CGU). The caller
/// leaves `module.pending = Some(key)`; `codegen` registers the output paths
/// and `join_codegen` finishes the deferred Stage-B jobs once all CGUs exist.
pub(crate) fn run_until_or_defer(
    key: u32,
    prof: &SelfProfilerRef,
    emitter: &SharedEmitter,
) -> Option<Finished> {
    let sprof = prof.clone();
    let sem = emitter.clone();
    lower::set_cgu_steal(Some(std::rc::Rc::new(move || {
        step_once(&sprof, &sem)
    })));
    let mut g = store_lock();
    loop {
        if let Some(r) = g.done.remove(&key) {
            lower::set_cgu_steal(None);
            return Some(match r {
                Ok(f) => f,
                Err(p) => {
                    drop(g);
                    propagate_worker_panic(p)
                }
            });
        }
        drop(g);
        if step_once(prof, emitter)
            || (pass_enabled("PLIRON_CGUSTEAL")
                && pliron_clif_lower::lower::steal_fnjob())
        {
            g = store_lock();
            continue;
        }
        g = store_lock();
        if !g.done.contains_key(&key) && !g.has_runnable() {
            if !g.incr && g.has_unsubmitted_wait() {
                lower::set_cgu_steal(None);
                return None;
            }
            g = cv_wait(g);
        }
    }
}

/// Called from `WriteBackendMethods::codegen` for a module left `pending`:
/// returns `Some(fin)` if a worker completed it in the meantime, otherwise
/// records its output paths for [`finish_deferred`] and returns `None`.
pub(crate) fn take_done_or_defer(
    key: u32,
    obj_path: Option<PathBuf>,
    ir_path: Option<PathBuf>,
) -> Option<Finished> {
    let mut g = store_lock();
    if let Some(r) = g.done.remove(&key) {
        return Some(match r {
            Ok(f) => f,
            Err(p) => {
                drop(g);
                propagate_worker_panic(p)
            }
        });
    }
    g.deferred.push(DeferredOut {
        key,
        obj_path,
        ir_path,
    });
    None
}

/// Mark any unsubmitted CGU ordinals as published (called before draining
/// deferred jobs or fat-LTO pending jobs).
pub(crate) fn mark_unsubmitted_published() {
    store_lock().mark_unsubmitted_published();
}

/// Called from `CodegenBackend::join_codegen` after rustc's coordinator has
/// exited (all CGUs submitted, no jobserver tokens held). Drains every
/// remaining Stage-B job and writes the registered deferred output files.
pub(crate) fn finish_deferred(sess: &Session) {
    let (serial, deferred) = {
        let mut g = store_lock();
        if g.deferred.is_empty() {
            return;
        }
        g.mark_unsubmitted_published();
        (g.serial_defer, std::mem::take(&mut g.deferred))
    };
    let prof = &sess.prof;
    if serial {
        // Strict ascending `ord` order on the main thread (keeps bisect deterministic).
        loop {
            let job = {
                let mut g = store_lock();
                let Some(pos) = g
                    .ready
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, j)| j.ord)
                    .map(|(i, _)| i)
                else {
                    break;
                };
                g.ready.remove(pos).unwrap()
            };
            let jkey = job.key;
            let jord = job.ord;
            let r = catch_unwind(AssertUnwindSafe(|| run_job(job, prof)));
            let mut post_err = None;
            {
                let mut g = store_lock();
                match r {
                    Ok(RunOut::Done { key, out }) => {
                        g.done.insert(key, Ok(out));
                    }
                    Ok(RunOut::Published { .. }) => {
                        unreachable!("serial deferred job must be Step::B");
                    }
                    Err(p) => {
                        let p = match p.downcast::<HostFatal>() {
                            Ok(hf) => {
                                post_err = Some(hf.0);
                                Box::new(FatalErrorMarker) as Box<dyn std::any::Any + Send>
                            }
                            Err(p) => p,
                        };
                        g.done.insert(jkey, Err(p));
                        if jord != u32::MAX {
                            g.published.insert(jord);
                            release_parked(&mut g);
                        }
                    }
                }
            }
            if let Some(msg) = post_err {
                sess.dcx().err(msg);
            }
        }
    } else {
        let n = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .min(deferred.len());
        let errs: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let drain = || {
            pliron_cfg::jearena::bind_thread();
            loop {
                if step_once_impl(prof, ErrSink::Collect(&errs)) {
                    pliron_cfg::jearena::purge_epoch();
                    continue;
                }
                let g = store_lock();
                if g.ready.is_empty() && g.parked.is_empty() && g.inflight == 0 {
                    break;
                }
                if !g.has_runnable() {
                    drop(cv_wait(g));
                }
            }
        };
        std::thread::scope(|s| {
            for _ in 1..n {
                s.spawn(drain);
            }
            drain();
        });
        for msg in errs.into_inner().unwrap_or_else(|e| e.into_inner()) {
            sess.dcx().err(msg);
        }
    }
    let mut g = store_lock();
    for d in deferred {
        let Some(r) = g.done.remove(&d.key) else {
            continue;
        };
        match r {
            Ok(fin) => {
                if let Some(p) = d.obj_path {
                    std::fs::write(&p, &fin.obj).expect("write object");
                }
                if let Some(p) = d.ir_path {
                    std::fs::write(&p, &fin.ir).expect("write ir");
                }
            }
            Err(p) => {
                drop(g);
                propagate_worker_panic(p);
            }
        }
    }
}

/// Every ordinal in `needs` has published.
fn covered(published: &rustc_hash::FxHashSet<u32>, needs: &[u32]) -> bool {
    needs.iter().all(|o| published.contains(o))
}

/// Release parked stage-B jobs whose `needs` are now fully published.
// r[impl par.pool.release]
fn release_parked(g: &mut Store) {
    let ready: Vec<u32> = g
        .parked
        .iter()
        .filter(|(_, j)| covered(&g.published, &j.needs))
        .map(|(&o, _)| o)
        .collect();
    for o in ready {
        let j = g.parked.remove(&o).unwrap();
        g.ready.push_back(j);
    }
}

fn emit_err(emitter: &SharedEmitter, msg: String) {
    DiagCtxt::new(Box::new(emitter.clone())).handle().err(msg);
}

/// `PLIRON_XCGU_SHARE` parallel replication: fill in the copy bodies
/// modgen left as shells, before anything downstream can look at them.
/// Runs on whichever thread executes the job (worker, or the main thread
/// under mthelp) — the template lock inside serializes the read side
/// (see xcgu_share.rs).
fn replicate_share(job: &mut Job) {
    if job.share_repl.is_empty() {
        return;
    }
    crate::xcgu_share::replicate_job(
        &mut job.parts.ctx,
        &mut job.parts.st,
        job.parts.module,
        &job.share_repl,
    );
}

// r[impl par.pool.stages]
fn run_job(mut job: Job, prof: &SelfProfilerRef) -> RunOut {
    let host = WorkerHost {
        prof: Arc::new(RustcProf(prof.clone())),
        sse42: job.cfg.sse42,
    };
    match job.step {
        Step::A => {
            pliron_cfg::mark(&format!("stageA+ {} ord={}", job.name, job.ord));
            if job.ord == 0 && pliron_cfg::env_is("PLIRON_TEST_SHIM_LATE", "1") {
                shim_late();
            }
            replicate_share(&mut job);
            let mut cc = cc_begin(&job, crate::cgucache::Mode::Staged);
            if let Some(c) = cc.as_mut()
                && let Some(e) = &c.hit
                && !crate::cgucache::check()
                && State::facts_publish_bytes(&e.facts, job.ord)
            {
                crate::cgucache::HITS_A.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                crate::cgucache::note("cgucache-hitA", &job.name);
                c.skipped = true;
                c.queries = e.queries.clone();
                job.cc = cc;
                job.step = Step::B;
                return RunOut::Published { job };
            }
            let pre_lto_ir = cc.as_mut().and_then(|c| c.lto_ir.take());
            let (ir, lto_ir) = finish_pre_with(
                &mut job.parts.ctx,
                &mut job.parts.st,
                job.parts.module,
                &job.name,
                &job.cfg,
                pre_lto_ir,
            );
            job.ir = ir;
            job.lto_ir = lto_ir;
            let _siro = tracing::info_span!(target: "pliron::phase", "iropt").entered();
            let _pgiro = prof.generic_activity("pliron_iropt");
            let t = std::time::Instant::now();
            iropt_head(
                &mut job.parts.ctx,
                &mut job.parts.st,
                prof,
                &job.name,
                &job.cfg,
                FactsMode::Publish(job.ord),
            );
            job.iropt += t.elapsed();
            if let Some(mut c) = cc.take() {
                let facts = job.parts.st.facts_bytes(&job.parts.ctx);
                c.queries = job.parts.st.adopt_queries(&job.parts.ctx);
                match &c.hit {
                    Some(e) => crate::cgucache::check_facts(&job.name, e, &facts, &c.queries),
                    None => crate::cgucache::put_a(
                        &c.a,
                        &crate::cgucache::EntryA { facts, queries: c.queries.clone() },
                    ),
                }
                job.cc = Some(c);
            }
            if env_is("PLIRON_IRCOMPACT", "1") {
                let dropped = job.parts.ctx.compact_ir_pools();
                if pliron_cfg::env_set("PLIRON_MEM_MARK") {
                    pliron_cfg::mark(&format!(
                        "ircompact {} dropped-result/operand/succ/barg/region={dropped:?}",
                        job.name
                    ));
                }
            }
            job.step = Step::B;
            pliron_cfg::mark(&format!("publish {} ord={} ir={:?}", job.name, job.ord, job.parts.ctx.ir_stats()));
            if pliron_cfg::env_set("PLIRON_MEM_MARK") {
                pliron_cfg::mark(&format!("ctxmem {} {}", job.name, job.parts.ctx.mem_report()));
                pliron_cfg::mark(&format!("ctxlen {} {}", job.name, job.parts.ctx.mem_len_report()));
                // Memory attribution: constants' undef shells, their
                // duplicate ratio, and the unused part a boundary sweep
                // could collect. `escaped` covers the non-IR edges
                // through global initializers and aggregate constants.
                {
                    use rustc_hash::FxHashSet;
                    let ctx = &job.parts.ctx;
                    let st = &job.parts.st;
                    let mut escaped = FxHashSet::default();
                    escaped.extend(st.globals.values().filter_map(|g| g.init));
                    for c in st.consts.values_unordered() {
                        if let crate::context::ConstVal::Agg(vs) = c {
                            escaped.extend(vs.iter().copied());
                        }
                    }
                    let (mut total, mut undef, mut unused) = (0usize, 0usize, 0usize);
                    let mut keys = FxHashSet::default();
                    let mut ukeys = FxHashSet::default();
                    let mut unused_keys = FxHashSet::default();
                    for (v, cv) in st.consts.iter_unordered() {
                        total += 1;
                        let key = (v.get_type(ctx), cv);
                        keys.insert(key);
                        let is_undef = v
                            .defining_op()
                            .is_some_and(|op| Operation::is_op::<UndefOp>(op, ctx));
                        if is_undef {
                            undef += 1;
                            ukeys.insert(key);
                            if !v.is_used(ctx) && !escaped.contains(&v) {
                                unused += 1;
                                unused_keys.insert(key);
                            }
                        }
                    }
                    pliron_cfg::mark(&format!(
                        "constmem {} total={total} uniq={} undef={undef} undefuniq={} unused={unused} unuseduniq={}",
                        job.name,
                        keys.len(),
                        ukeys.len(),
                        unused_keys.len(),
                    ));
                }
                // Ops per function with a body, and what is unreachable
                // from the CGU's own emitted (non-local or used) symbols.
                let ctx = &job.parts.ctx;
                let st = &job.parts.st;
                let mut per: Vec<(usize, String, String)> = st
                    .funcs
                    .iter()
                    .filter(|(_, f)| pliron_ir_opt::has_body(ctx, f.op))
                    .map(|(n, f)| {
                        let k = pliron_ir_opt::inline::blocks(ctx, f.op)
                            .into_iter()
                            .map(|b| pliron_ir_opt::inline::ops(ctx, b).len())
                            .sum::<usize>();
                        (k, format!("{:?}", f.linkage), n.clone())
                    })
                    .collect();
                per.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                let tot: usize = per.iter().map(|p| p.0).sum();
                let mut by_link: rustc_hash::FxHashMap<String, (usize, usize)> = Default::default();
                for (k, l, _) in &per {
                    let e = by_link.entry(l.clone()).or_default();
                    e.0 += 1;
                    e.1 += k;
                }
                pliron_cfg::mark(&format!("fnmem {} bodies={} ops-in-bodies={tot} by-linkage={by_link:?}", job.name, per.len()));
                if pliron_cfg::env_set("PLIRON_MEM_DEADPROBE") {
                    let before: rustc_hash::FxHashSet<String> = per.iter().filter(|p| st.dead_fns.contains(p.2.as_str())).map(|p| p.2.clone()).collect();
                    let nb = st.dead_fns.len();
                    let st = &mut job.parts.st;
                    pliron_ir_opt::inline::dead_fns(ctx, st);
                    let dead_ops: usize = per.iter().filter(|p| st.dead_fns.contains(p.2.as_str()) && !before.contains(&p.2)).map(|p| p.0).sum();
                    let ndead = st.dead_fns.len() - nb;
                    let pre_ops: usize = per.iter().filter(|p| before.contains(&p.2)).map(|p| p.0).sum();
                    let unopt_ops: usize = per.iter().filter(|p| st.dead_unopt.contains(p.2.as_str())).map(|p| p.0).sum();
                    pliron_cfg::mark(&format!("deadprobe {} {ndead} new, {dead_ops} ops; already dead {} fns {pre_ops} ops ({}%); dead_unopt {unopt_ops} ops", job.name, before.len(), pre_ops * 100 / tot.max(1)));
                }
                for (k, l, n) in per.iter().take(8) {
                    pliron_cfg::mark(&format!("fnmem-top {} {k} {l} {n}", job.name));
                }
            }
            RunOut::Published { job }
        }
        Step::B => {
            pliron_cfg::mark(&format!("stageB+ {} ord={}", job.name, job.ord));
            // CGU tier: key B, then the stored output or the rest of the work.
            let mut cc_b = None;
            if let Some(mut c) = job.cc.take() {
                let digest = State::adopt_digest(&c.queries, job.ord);
                let kb = crate::cgucache::key_b(&c.a, &digest);
                crate::cgucache::attr_b(&job.name, job.ord, &c.a, &kb, &c.queries, 0);
                let stored = crate::cgucache::get_b(&kb);
                if let Some(f) = stored {
                    if !crate::cgucache::check() {
                        crate::cgucache::HITS_B.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        crate::cgucache::note("cgucache-hitB", &job.name);
                        crate::cgucache::attr_out(&job.name, &f);
                        crate::xdedup::record_cgu_obj(&job.name, job.ord, &f.obj);
                        return RunOut::Done { key: job.key, out: f };
                    }
                    cc_b = Some(CcB { kb, digest: Some(digest), stored: Some(f) });
                } else {
                    crate::cgucache::MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::cgucache::note("cgucache-miss", &job.name);
                    cc_b = Some(CcB { kb, digest: Some(digest), stored: None });
                }
                if c.skipped {
                    // Entry A without entry B: stage A's work after all, its
                    // facts already published (from the entry) and checked.
                    let (ir, lto_ir) = finish_pre_with(
                        &mut job.parts.ctx,
                        &mut job.parts.st,
                        job.parts.module,
                        &job.name,
                        &job.cfg,
                        c.lto_ir.take(),
                    );
                    job.ir = ir;
                    job.lto_ir = lto_ir;
                    let t = std::time::Instant::now();
                    iropt_head(
                        &mut job.parts.ctx,
                        &mut job.parts.st,
                        prof,
                        &job.name,
                        &job.cfg,
                        FactsMode::Skip,
                    );
                    job.iropt += t.elapsed();
                    let facts = job.parts.st.facts_bytes(&job.parts.ctx);
                    let queries = job.parts.st.adopt_queries(&job.parts.ctx);
                    if let Some(e) = &c.hit {
                        crate::cgucache::check_facts(&job.name, e, &facts, &queries);
                    }
                }
            }
            let _siro = tracing::info_span!(target: "pliron::phase", "iropt").entered();
            let _pgiro = prof.generic_activity("pliron_iropt");
            let t = std::time::Instant::now();
            // Under the CGU tier the adopt returns the digest of what it
            // read, for `cc_finish` to hold against key B's.
            let adopted = iropt_tail(
                &mut job.parts.ctx,
                &mut job.parts.st,
                prof,
                &job.name,
                &job.cfg,
                Some(Adopt { lo: 0, ord: job.ord, all: job.adopt_all, digest: cc_b.is_some() }),
            );
            job.iropt += t.elapsed();
            // Owned, so `PLIRON_LOWERFREE` can drop it mid-lowering.
            let mut ctx = Some(job.parts.ctx);
            let out = finish_b(
                lower::CtxSlot::Own(&mut ctx),
                &mut job.parts.st,
                job.parts.module,
                &job.name,
                &job.cfg,
                &host,
                job.ir,
                job.lto_ir,
                job.iropt,
            );
            pliron_cfg::mark(&format!("doneB {} ord={}", job.name, job.ord));
            pliron_cfg::jearena::purge_at(1);
            cc_finish(&job.name, cc_b, adopted.as_deref(), &out);
            crate::xdedup::record_cgu_obj(&job.name, job.ord, &out.obj);
            RunOut::Done { key: job.key, out }
        }
        Step::Whole => {
            replicate_share(&mut job);
            let mut cc_b = None;
            let mut pre_lto_ir = None;
            if let Some(mut c) = cc_begin(&job, crate::cgucache::Mode::Whole) {
                let kb = crate::cgucache::key_b(&c.a, b"");
                match crate::cgucache::get_b(&kb) {
                    Some(f) if !crate::cgucache::check() => {
                        crate::cgucache::HITS_B.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        crate::cgucache::note("cgucache-hitB", &job.name);
                        return RunOut::Done { key: job.key, out: f };
                    }
                    stored => {
                        if stored.is_none() {
                            crate::cgucache::MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            crate::cgucache::note("cgucache-miss", &job.name);
                        }
                        pre_lto_ir = c.lto_ir.take();
                        cc_b = Some(CcB { kb, digest: None, stored });
                    }
                }
            }
            let (ir, lto_ir) = finish_pre_with(
                &mut job.parts.ctx,
                &mut job.parts.st,
                job.parts.module,
                &job.name,
                &job.cfg,
                pre_lto_ir,
            );
            job.ir = ir;
            job.lto_ir = lto_ir;
            if job.cfg.optimize {
                let _siro = tracing::info_span!(target: "pliron::phase", "iropt").entered();
                let _pgiro = prof.generic_activity("pliron_iropt");
                let t = std::time::Instant::now();
                iropt_head(
                    &mut job.parts.ctx,
                    &mut job.parts.st,
                    prof,
                    &job.name,
                    &job.cfg,
                    FactsMode::Skip,
                );
                iropt_tail(
                    &mut job.parts.ctx,
                    &mut job.parts.st,
                    prof,
                    &job.name,
                    &job.cfg,
                    None,
                );
                job.iropt += t.elapsed();
            }
            let mut ctx = Some(job.parts.ctx);
            let out = finish_b(
                lower::CtxSlot::Own(&mut ctx),
                &mut job.parts.st,
                job.parts.module,
                &job.name,
                &job.cfg,
                &host,
                job.ir,
                job.lto_ir,
                job.iropt,
            );
            pliron_cfg::jearena::purge_at(1);
            cc_finish(&job.name, cc_b, None, &out);
            RunOut::Done { key: job.key, out }
        }
    }
}

/// `PLIRON_TEST_SHIM_LATE=1` (test hook, stanza `cgucache` leg `shimlate`):
/// the allocator shim's stage A waits until another CGU has published its
/// facts (at most 60 s), the schedule that made the chunked path depend on
/// thread timing before [`CHUNK_ORD0`]. Changes no output of a correct build.
fn shim_late() {
    let t = std::time::Instant::now();
    while State::facts_publishes() == 0 && t.elapsed().as_secs() < 60 {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The first chunk's ordinal on the chunked path (`finish_module_chunk`).
/// Chunk `i` publishes under `CHUNK_ORD0 + i` and adopts from ordinals
/// `CHUNK_ORD0..` only. The allocator shim publishes ordinal 0 from a pool
/// worker, at a time no chunk waits for: when chunks started at 0, a late
/// shim overwrote chunk 0's facts and chunk 1 adopted the shim's instead
/// (a compile that depended on thread timing; the CGU tier's key B saw it
/// as a miss, `docs/history/2026-12-25-cgu-tier-g.md` §9).
pub(crate) const CHUNK_ORD0: u32 = 1;

/// The CGU tier on the serial staged paths (`finish_module_chunk`): what
/// [`cc_serial_begin`] decided, carried through the CGU's passes.
pub(crate) struct SerialCc {
    a: [u8; 32],
    lto_ir: Option<Vec<u8>>,
    hit: Option<crate::cgucache::EntryA>,
    /// Facts published from entry A: stage A's head runs with
    /// `FactsMode::Skip`.
    published: bool,
    /// Key B once known, and in check mode the stored output under it.
    kb: Option<[u8; 32]>,
    /// The adopted facts' digest in `kb` (staged CGUs).
    digest: Option<Vec<u8>>,
    stored: Option<Finished>,
}

impl SerialCc {
    pub(crate) fn take_lto_ir(&mut self) -> Option<Vec<u8>> {
        self.lto_ir.take()
    }
}

pub(crate) enum CcStart {
    /// The CGU's stored output: nothing to run.
    Done(Finished),
    /// Run the CGU (with the tier's state, unless it is bypassed).
    Run(Option<SerialCc>),
}

/// Key A for a CGU finished inline, and whatever it lets the caller skip.
/// `staged`: the CGU publishes facts under `ord` and adopts its
/// predecessors' (`cfg.optimize && cfg.xfacts`), else it is one stage.
pub(crate) fn cc_serial_begin(
    ctx: &Context,
    st: &State,
    module: Ptr<Operation>,
    name: &str,
    cfg: &CrateCfg,
    staged: bool,
    ord: u32,
) -> CcStart {
    use crate::cgucache;
    use std::sync::atomic::Ordering::Relaxed;
    if !cgucache::on() {
        return CcStart::Run(None);
    }
    if staged && holding() {
        cgucache::BYPASSED.fetch_add(1, Relaxed);
        cgucache::note("cgucache-bypass xfacts-all", name);
        return CcStart::Run(None);
    }
    let mode = if staged { cgucache::Mode::Staged } else { cgucache::Mode::Whole };
    let t = std::time::Instant::now();
    let ka = cgucache::key_a(ctx, st, module, name, cfg, mode);
    pliron_cfg::trace("cgucache-keyA", t.elapsed().as_secs_f64() * 1e3, name);
    let ka = match ka {
        Ok(ka) => ka,
        Err(why) => {
            cgucache::BYPASSED.fetch_add(1, Relaxed);
            cgucache::note(&format!("cgucache-bypass {why}"), name);
            return CcStart::Run(None);
        }
    };
    let a = ka.hash;
    let mut cc = SerialCc { a, lto_ir: ka.lto_ir, hit: None, published: false, kb: None, digest: None, stored: None };
    if !staged {
        let kb = cgucache::key_b(&a, b"");
        match cgucache::get_b(&kb) {
            Some(f) if !cgucache::check() => {
                cgucache::HITS_B.fetch_add(1, Relaxed);
                cgucache::note("cgucache-hitB", name);
                return CcStart::Done(f);
            }
            stored => {
                if stored.is_none() {
                    cgucache::MISSES.fetch_add(1, Relaxed);
                    cgucache::note("cgucache-miss", name);
                }
                cc.kb = Some(kb);
                cc.stored = stored;
            }
        }
        return CcStart::Run(Some(cc));
    }
    cc.hit = cgucache::get_a(&a);
    if let Some(e) = &cc.hit
        && !cgucache::check()
        && State::facts_publish_bytes(&e.facts, ord)
    {
        cgucache::HITS_A.fetch_add(1, Relaxed);
        cgucache::note("cgucache-hitA", name);
        cc.published = true;
        let digest = State::adopt_digest_since(&e.queries, CHUNK_ORD0, ord);
        let kb = cgucache::key_b(&a, &digest);
        if let Some(f) = cgucache::get_b(&kb) {
            cgucache::HITS_B.fetch_add(1, Relaxed);
            cgucache::note("cgucache-hitB", name);
            return CcStart::Done(f);
        }
        cgucache::MISSES.fetch_add(1, Relaxed);
        cgucache::note("cgucache-miss", name);
        cc.kb = Some(kb);
        cc.digest = Some(digest);
    }
    CcStart::Run(Some(cc))
}

impl SerialCc {
    /// How stage A's head publishes: not at all when entry A already did.
    pub(crate) fn facts_mode(&self, ord: u32) -> FactsMode {
        if self.published { FactsMode::Skip } else { FactsMode::Publish(ord) }
    }

    /// After a staged CGU's `iropt_head`: store or check entry A, then look
    /// up key B. A stored output returned here replaces the rest of the CGU.
    pub(crate) fn after_head(&mut self, ctx: &Context, st: &State, name: &str, ord: u32) -> Option<Finished> {
        use crate::cgucache;
        use std::sync::atomic::Ordering::Relaxed;
        let t = std::time::Instant::now();
        let facts = st.facts_bytes(ctx);
        let queries = st.adopt_queries(ctx);
        pliron_cfg::trace("cgucache-facts", t.elapsed().as_secs_f64() * 1e3, name);
        match &self.hit {
            Some(e) => cgucache::check_facts(name, e, &facts, &queries),
            None => cgucache::put_a(&self.a, &cgucache::EntryA { facts, queries: queries.clone() }),
        }
        if self.kb.is_some() {
            return None;
        }
        let digest = State::adopt_digest_since(&queries, CHUNK_ORD0, ord);
        let kb = cgucache::key_b(&self.a, &digest);
        self.digest = Some(digest);
        match cgucache::get_b(&kb) {
            Some(f) if !cgucache::check() => {
                cgucache::HITS_B.fetch_add(1, Relaxed);
                cgucache::note("cgucache-hitB", name);
                return Some(f);
            }
            stored => {
                if stored.is_none() {
                    cgucache::MISSES.fetch_add(1, Relaxed);
                    cgucache::note("cgucache-miss", name);
                }
                self.kb = Some(kb);
                self.stored = stored;
            }
        }
        None
    }

    /// Store the CGU's output, or in check mode compare it. `adopted`: the
    /// digest [`State::facts_adopt_digest`] returned.
    pub(crate) fn finish(self, name: &str, out: &Finished, adopted: Option<&[u8]>) {
        let cc_b = self.kb.map(|kb| CcB { kb, digest: self.digest, stored: self.stored });
        cc_finish(name, cc_b, adopted, out);
    }
}

/// Key B of a CGU being compiled: what [`cc_finish`] stores under.
struct CcB {
    kb: [u8; 32],
    /// The adopted facts' digest in `kb`; `None` for a one-stage CGU.
    digest: Option<Vec<u8>>,
    /// The entry under `kb` (check mode).
    stored: Option<Finished>,
}

/// Store a CGU's output under key B, or in check mode compare it with the
/// stored one. A staged CGU's adopt must have read the facts key B's
/// digest describes (`adopted`): otherwise the adopt saw an ordinal that
/// published after the digest was taken, which the schedule should make
/// impossible, and the output is not what key B names. Unconditional:
/// such an output is never stored, and check mode panics.
fn cc_finish(name: &str, cc_b: Option<CcB>, adopted: Option<&[u8]>, out: &Finished) {
    let Some(b) = cc_b else { return };
    crate::cgucache::attr_out(name, out);
    if let Some(d) = &b.digest
        && adopted != Some(d.as_slice())
    {
        crate::cgucache::RACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::cgucache::note("cgucache-race", name);
        if crate::cgucache::check() {
            panic!(
                "PLIRON_CGUCACHE_CHECK: CGU {name}: the facts its adopt read differ from the \
                 digest in key B: an ordinal published between the two (a schedule bug)"
            );
        }
        return;
    }
    match b.stored {
        Some(stored) => crate::cgucache::check_b(name, &stored, out),
        None => crate::cgucache::put_b(&b.kb, out),
    }
}

// ---- pliron-side helpers, ported from `CodegenCx` (which is tcx-bound). ---

fn type_func(ctx: &mut Context, args: &[TypeHandle], ret: TypeHandle) -> TypeHandle {
    FuncType::get(ctx, ret, args.to_vec(), false).into()
}

fn type_ptr(ctx: &mut Context) -> TypeHandle {
    PointerType::get(ctx, 0).into()
}

fn type_void(ctx: &mut Context) -> TypeHandle {
    VoidType::get(ctx).into()
}

pub(crate) fn ident(st: &mut State, sym: &str) -> Identifier {
    if let Some(i) = st.sym_to_ident.get(sym) {
        return i.clone();
    }
    st.counter += 1;
    let mut s = format!("s{}_", st.counter);
    s.extend(sym.chars().map(|c| {
        if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        }
    }));
    let id = Identifier::try_new(s.clone()).unwrap();
    st.sym_to_ident.insert(sym.to_string(), id.clone());
    st.ident_to_sym.insert(s, sym.to_string());
    id
}

fn append_to_module(ctx: &mut Context, module: Ptr<Operation>, op: Ptr<Operation>) {
    let m = Operation::get_op::<ModuleOp>(module, ctx).unwrap();
    m.append_operation(ctx, op, 0);
}

pub(crate) fn declare_fn_sym(
    ctx: &mut Context,
    st: &mut State,
    module: Ptr<Operation>,
    sym: &str,
    fn_ty: TypeHandle,
    linkage: Linkage,
    exts: Exts,
) -> Ptr<Operation> {
    if let Some(f) = st.funcs.get_mut(sym) {
        if linkage != Linkage::Import {
            f.linkage = linkage;
            f.exts = exts;
            f.ty = fn_ty;
        }
        return f.op;
    }
    let id = ident(st, sym);
    let op = {
        let fty = TypedHandle::<FuncType>::from_handle(fn_ty, ctx).unwrap();
        let op = FuncOp::new(ctx, id, fty).get_operation();
        append_to_module(ctx, module, op);
        op
    };
    st.funcs.insert(
        sym.to_string(),
        FuncInfo {
            op,
            ty: fn_ty,
            linkage,
            exts,
            no_inline: false,
            always_inline: false,
            inline_hint: false,
            cold: false,
            nounwind: false,
            odr: false,
            sret_ty: None,
            frozen: Vec::new(),
            noalias: Vec::new(),
            nonnull: Vec::new(),
            ret_nonnull: 0,
            nparams: 0,
            tail_cc: false,
            target_features: 0,
        },
    );
    op
}

/// `PLIRON_DUMPFN=<substr>`: dump the pliron IR of matching functions
/// after select IR-opt phases (`pliron::dump` tracing target) — the
/// per-function counterpart to `PLIRON_DUMP_OPT`'s whole-module dumps.
fn dumpfn(ctx: &Context, st: &State, phase: &str) {
    let Some(want) = env_get("PLIRON_DUMPFN") else {
        return;
    };
    for (name, f) in &st.funcs {
        if !name.contains(&want) || !pliron_ir_opt::has_body(ctx, f.op) {
            continue;
        }
        tracing::info!(target: "pliron::dump", "==== {phase} {name} ====\n{}", f.op.deref(ctx).disp(ctx));
    }
}

fn print_ir(ctx: &Context, module: Ptr<Operation>) -> String {
    module.deref(ctx).disp(ctx).to_string()
}

// ---- the deferred pipeline, shared with the serial `finish_module`. ----

/// Everything before IR-opt proper: the `--emit llvm-asm`/`PLIRON_DUMP`
/// print, the O0 always-inline round, PGO instrument/load.
// r[impl iropt.o0]
pub(crate) fn finish_pre(
    ctx: &mut Context,
    st: &mut State,
    module: Ptr<Operation>,
    name: &str,
    cfg: &CrateCfg,
) -> (String, Option<Vec<u8>>) {
    finish_pre_with(ctx, st, module, name, cfg, None)
}

pub(crate) fn finish_pre_with(
    ctx: &mut Context,
    st: &mut State,
    module: Ptr<Operation>,
    name: &str,
    cfg: &CrateCfg,
    pre_lto_ir: Option<Vec<u8>>,
) -> (String, Option<Vec<u8>>) {
    let lto_ir = if (st.lto_payload.is_some() || cfg.fat_lto) && pass_enabled("PLIRON_LTO_IR") {
        let encoded = pre_lto_ir.or_else(|| crate::lto_ir::encode_module(ctx, st, module));
        if let Some(bytes) = encoded {
            if let Some(slot) = st.lto_payload.as_mut() {
                if cfg.fat_lto {
                    *slot = crate::lto::embedded_payload_with_ir(bytes.clone());
                    Some(bytes)
                } else {
                    // Move into the embedded object payload; `lto::fat` falls
                    // back to reading it from the object when `lto_ir` is None.
                    *slot = crate::lto::embedded_payload_with_ir(bytes);
                    None
                }
            } else {
                Some(bytes)
            }
        } else {
            None
        }
    } else {
        None
    };
    let ir = if cfg.emit_ir {
        print_ir(ctx, module)
    } else {
        String::new()
    };
    if env_set("PLIRON_DUMP") && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::dump", "==== {name} ====\n{ir}")
    }
    if cfg.optimize {
        pliron_ir_opt::dbg::drop_spills(ctx, st);
    }
    if !cfg.optimize && pass_enabled("PLIRON_ALWAYS_INLINE") {
        inline::run(
            ctx,
            st,
            inline::Mode::ALWAYS_ONLY,
            None,
            true,
            None,
            &mut None,
        );
        domcheck::run(ctx, st, "always-inline");
        inline::dead_fns(ctx, st);
    }
    // PGO: `PLIRON_PGO=<dir>` instruments every body (source-level
    // attribution -- the inliner clones counters, keeping counts on the
    // callee), `PLIRON_PGO_USE=<file>` loads a profile before the
    // pipeline. Both run after the O0 always-inline round so
    // fingerprints are computed at the same CFG stage in gen and use
    // builds.
    if env_set("PLIRON_PGO") || env_set("PLIRON_PGO_USE") {
        let fmt = cfg.fmt;
        let mut asm = None;
        if env_set("PLIRON_PGO") {
            if cfg.icp.is_some() && pliron_ir_opt::devirt::any_sites(ctx, st) {
                // The value-profile hook `pgo::instrument` calls at every
                // indirect-call site.
                let ptr = type_ptr(ctx);
                let void = type_void(ctx);
                let fty = type_func(ctx, &[ptr, ptr], void);
                declare_fn_sym(
                    ctx,
                    st,
                    module,
                    pliron_ir_opt::devirt::ICALL_SYM,
                    fty,
                    Linkage::Import,
                    Exts::default(),
                );
            }
            // Post-inline memop instrumentation runs in `iropt_head` (after
            // plain `inline2`) so callers keep separate context-sensitive
            // sites; declare runtime imports while `module` is in scope.
            if fmt != pgo::ObjFmt::Wasm && pgo::memop_on() {
                let ptr = type_ptr(ctx);
                let i64t: pliron::r#type::TypeHandle =
                    pliron::builtin::types::IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signless).into();
                let void = type_void(ctx);
                let fty = type_func(ctx, &[ptr, i64t], void);
                declare_fn_sym(ctx, st, module, pgo::MEMOP_SYM, fty, Linkage::Import, Exts::default());
                let rty = type_func(ctx, &[ptr], void);
                declare_fn_sym(ctx, st, module, "__pliron_prof_memop_register", rty, Linkage::Import, Exts::default());
                declare_fn_sym(ctx, st, module, "__pliron_prof_register", rty, Linkage::Import, Exts::default());
            }
            let crate_id = cfg.icp.as_ref().map_or((0, 0), |c| (c.crate_id, c.crate_hash));
            let (hdr, ctor, _) = pgo::instrument(ctx, st, name, fmt, crate_id);
            if !hdr.is_empty() {
                asm = pgo::ctor_asm(&hdr, &ctor, cfg.target.is_aarch64(), fmt);
            }
        }
        if let Some(f) = env_get("PLIRON_PGO_USE") {
            let cgu_hash = pgo::cgu_hash(name);
            if let Some(c) = &cfg.icp {
                // The profiled targets this CGU is the home of get their
                // alias; this crate's copies of a dependency's targets
                // take the dependency's profile records.
                if let Some(homes) = c.targets.by_cgu.get(&cgu_hash) {
                    pliron_ir_opt::devirt::define_aliases(ctx, st, cgu_hash, homes.iter().map(String::as_str));
                }
                for (local, prof) in &c.targets.bodies.dep_local {
                    if st.funcs.get(local).is_some_and(|f| pliron_ir_opt::has_body(ctx, f.op)) {
                        st.prof_as.insert(local.clone(), prof.clone());
                    }
                }
            }
            pgo::load(ctx, st, f);
            // `PLIRON_DEVIRT`: guard the targets the profile saw at each
            // indirect-call site.
            if let Some(c) = &cfg.icp {
                pliron_ir_opt::devirt::promote(
                    ctx,
                    st,
                    &mut pliron_ir_opt::devirt::Icp {
                        cgu: cgu_hash,
                        resolve: &|st, t| c.resolve(st, cgu_hash, t),
                        declare: &mut |ctx, st, sym, ty, exts| {
                            declare_fn_sym(ctx, st, module, sym, ty, Linkage::Import, exts);
                        },
                    },
                );
            }
            // `PLIRON_FIELD_HEAT`: weigh this CGU's field accesses.
            crate::field_order::resolve(name, st);
        }
        if let Some(a) = asm {
            // The ctor's `jmp __pliron_prof_register` resolves through the
            // splice's symbol map like any other callee -- declare the
            // import so Mach-O gets its `_` mangle (and every format a
            // real undefined symbol rather than an asm-only name).
            let ptr = type_ptr(ctx);
            let void = type_void(ctx);
            let fty = type_func(ctx, &[ptr], void);
            declare_fn_sym(
                ctx,
                st,
                module,
                "__pliron_prof_register",
                fty,
                Linkage::Import,
                Exts::default(),
            );
            st.asm.push_str(&a);
        }
    }
    (ir, lto_ir)
}

/// IR-opt through the xfacts point. `facts` picks the merge mode; a
/// `Publish` job then parks until its ordinal prefix has published.
// r[impl iropt.order]
pub(crate) fn iropt_head(
    ctx: &mut Context,
    st: &mut State,
    prof: &SelfProfilerRef,
    cgu: &str,
    cfg: &CrateCfg,
    facts: FactsMode,
) {
    pliron_ir_opt::opt_skip_init(ctx, st);
    st.record_xdedup_pre_sigs(ctx);
    // `PLIRON_TRACE=pliron::facts`: rustc's facts as the front end kept them.
    pliron_ir_opt::facts::report(ctx, st);
    // Copies nothing calls yet are emit-only fodder — mark them before
    // the IPO scans so `bodied`/`opt_body` leave them alone entirely.
    if st.earlydead {
        if st.deadfree {
            pt!(prof, cgu, "earlydead-free", inline::free_dead(ctx, st).1);
        } else {
            pt!(prof, cgu, "earlydead", inline::mark_dead_unopt(ctx, st));
        }
    }
    let mode = inline::Mode::of(&st.target);
    // `PLIRON_INLINE_CLEAN=1`: DCE + block merge on every body before the
    // inliner clones them (and again per caller inside `inline::run`).
    // Before the frozen-region tags, which pin blocks.
    if env_is("PLIRON_INLINE_CLEAN", "1") {
        pt!(prof, cgu, "clean", pliron_ir_opt::cleanup::clean_all(ctx, st));
    }
    if pass_enabled("PLIRON_FROZEN") {
        pt!(
            prof,
            cgu,
            "frozen",
            st.frozen = crate::context::frozen_values(ctx, st).into_iter().collect()
        );
    }
    if pass_enabled("PLIRON_NOALIAS_FWD") {
        pt!(
            prof,
            cgu,
            "noalias",
            st.noalias = crate::context::noalias_values(ctx, st)
                .into_iter()
                .map(|(v, d, w)| (v, (d, w)))
                .collect()
        );
    }
    if pass_enabled("PLIRON_NNARGS") {
        pt!(
            prof,
            cgu,
            "nnargs",
            st.nnargs = crate::context::nonnull_values(ctx, st)
                .into_iter()
                .collect()
        );
    }
    pliron_ir_opt::irstat::report(ctx, st, "pre-inline");
    // Run `#[inline(always)]` pass first (like LLVM's AlwaysInlinerPass) before
    // general bottom-up inlining: 1-line `#[inline(always)]` trait adapters
    // (e.g. `winnow::Parser::parse_next`, `LookMatcher::matches_inline`,
    // `FnOnce::call_once`) must expand into their callers *before* absorbing
    // huge non-`always_inline` callees and detonating into every call site.
    if pass_enabled("PLIRON_ALWAYS_INLINE") && !env_is("PLIRON_ALWAYS_PRE", "0") {
        let mut no_adj = None;
        pt!(
            prof,
            cgu,
            "inline-always",
            inline::run(
                ctx,
                st,
                inline::Mode::ALWAYS_ONLY,
                None,
                true,
                None,
                &mut no_adj
            )
        );
        pt!(prof, cgu, "always-dead", inline::dead_fns(ctx, st));
    }
    // `PLIRON_PGO_INLINE_TWOPHASE` (default-on since 2026-12-20; `=0` disables):
    // run the first `inline`/`inline2` round without PGO inline thresholds so
    // ordinary helpers inline normally, then run a second PGO-threshold pass.
    let memop_native = cfg.fmt != pgo::ObjFmt::Wasm && pgo::memop_on();
    let pgo_twophase = env_set("PLIRON_PGO_USE")
        && !env_is("PLIRON_PGO_INLINE", "0")
        && (env_is("PLIRON_PGO_INLINE_TWOPHASE", "1") || memop_native);
    if pgo_twophase {
        st.pgo_inline_suppress = true;
    }
    let mut adj = None;
    let d1 = pt!(
        prof,
        cgu,
        "inline",
        inline::run(
            ctx,
            st,
            mode,
            None,
            false,
            None,
            &mut adj
        )
    );
    // Second round: callsites that just moved into a hot caller (e.g.
    // `get`'s `hash_one` landing inside `main`'s probe loop) never got
    // scored in their new context -- re-run so the loop bonus applies.
    // Incremental: rescore only the callers round 1 inlined into, plus
    // callers of callees that lost a callsite (a now-single callee can
    // newly inline free there).
    let late = inline::late_copies(ctx, st, &adj);
    if pass_enabled("PLIRON_INLINE_ITER") && !(d1.callers.is_empty() && late.is_empty()) {
        let mut touched = d1.callers;
        touched.extend(late);
        if let Some(a) = &adj {
            for c in &d1.callees {
                if let Some(v) = a.callers_of.get(c) {
                    touched.extend(v.iter().cloned());
                }
            }
        }
        pt!(
            prof,
            cgu,
            "inline2",
            inline::run(
                ctx,
                st,
                mode,
                None,
                false,
                Some(&touched),
                &mut adj,
            )
        );
    }
    pt!(
        prof,
        cgu,
        "domcheck:inline",
        domcheck::run(ctx, st, "inline")
    );
    pliron_ir_opt::irstat::report(ctx, st, "post-inline");
    if env_is("PLIRON_IRCOMPACT_POSTINLINE", "1") {
        if pliron_cfg::env_set("PLIRON_MEM_MARK") {
            pliron_cfg::mark(&format!("ctxlen-postinline {cgu} {}", ctx.mem_len_report()));
        }
        let dropped = ctx.compact_ir_pools();
        if pliron_cfg::env_set("PLIRON_MEM_MARK") {
            pliron_cfg::mark(&format!(
                "ircompact-postinline {cgu} dropped-result/operand/succ/barg/region={dropped:?}"
            ));
            pliron_cfg::mark(&format!("ctxlen-compacted {cgu} {}", ctx.mem_len_report()));
        }
    }
    dumpfn(ctx, st, "inline");
    if memop_native {
        if env_set("PLIRON_PGO") {
            if let Some(mhdr) = pgo::instrument_memop(ctx, st, cgu, cfg.fmt) {
                let mctor = format!("{mhdr}_ctor");
                if let Some(masm) = pgo::memop_ctor_asm(&mhdr, &mctor, cfg.target.is_aarch64(), cfg.fmt) {
                    st.asm.push_str(&masm);
                }
            }
        } else if let Some(f) = env_get("PLIRON_PGO_USE") {
            pgo::load_memop(ctx, st, f);
        }
    }
    if pgo_twophase {
        st.pgo_inline_suppress = false;
        let mut adj_pgo = None;
        let dp = pt!(
            prof,
            cgu,
            "inline-pgo",
            inline::run(ctx, st, mode, None, false, None, &mut adj_pgo)
        );
        if pass_enabled("PLIRON_INLINE_ITER") && !dp.callers.is_empty() {
            let mut touched = dp.callers;
            if let Some(a) = &adj_pgo {
                for c in &dp.callees {
                    if let Some(v) = a.callers_of.get(c) {
                        touched.extend(v.iter().cloned());
                    }
                }
            }
            pt!(
                prof,
                cgu,
                "inline2-pgo",
                inline::run(ctx, st, mode, None, false, Some(&touched), &mut adj_pgo)
            );
        }
    }
    // `PLIRON_PARTINLINE=1` (opt-in): the entry guard of a callee the
    // inliner kept (enum drop glue: return unless the variant owns
    // something) is copied in front of each call, so the passes below fold
    // it where the caller knows the variant. Before `xcgu-home`: the
    // callee is often a cross-CGU copy, an import again after it.
    if env_is("PLIRON_PARTINLINE", "1") {
        pt!(prof, cgu, "partinline", pliron_ir_opt::partinline::run(ctx, st));
        pt!(prof, cgu, "domcheck:partinline", domcheck::run(ctx, st, "partinline"));
    }
    pt!(prof, cgu, "xcgu-home", inline::home_copies(ctx, st));
    // `PLIRON_XCRATE_BODY` imported bodies get the same teardown —
    // unconditionally: their real symbol is always exported upstream.
    pt!(prof, cgu, "xcrate-erased", inline::xcrate_erased(ctx, st));
    // Inlining kills most copy callsites — mark the dead ones now so
    // spec/sroa/constload/devirt never walk their emit-only bodies.
    // (devirt-inline below can still inline into a live caller; a copy
    // marked here stays callerless for good: aiming a call at it needs
    // a `Sym` const, which being untaken rules out.)
    if st.earlydead {
        if st.deadfree {
            pt!(prof, cgu, "earlydead2-free", inline::free_dead(ctx, st).1);
        } else {
            pt!(prof, cgu, "earlydead2", inline::mark_dead_unopt(ctx, st));
        }
    }
    if pass_enabled("PLIRON_SPEC") {
        pt!(prof, cgu, "spec", spec::run(ctx, st));
        pt!(prof, cgu, "domcheck:spec", domcheck::run(ctx, st, "spec"));
    }
    // `grew` tracks call-graph growth AFTER the round-1 fact analyses
    // (inline rounds 1+2 already sit inside every round-1 window): only
    // devirt's indirect->direct call rewrites and devirt-inline splices
    // can change a monotone fact fixpoint's output; sroa escape copies
    // are checked separately at the gates that stores/captures affect.
    let mut grew = false;
    // Emulated EH (wasm, COFF) unwinds through ordinary calls the body
    // scan can't see -- `llvm.wasm.throw`-class entries are declared
    // `!can_unwind` externs and `pliron.eh.rethrow` is a CallIntrinsicOp —
    // so nounwind.rs models them explicitly (THROWS + the rethrow check).
    // On COFF the inference also lets lowering skip the flag check after
    // calls that can't throw.
    if pass_enabled("PLIRON_NOUNWIND") || cfg.coff_eh {
        pt!(prof, cgu, "nounwind", nounwind::run(ctx, st));
    }
    if pass_enabled("PLIRON_SRET2REG") {
        pt!(prof, cgu, "sret2reg", abi::run(ctx, st));
        pt!(prof, cgu, "domcheck:abi", domcheck::run(ctx, st, "abi"));
    }
    if env_is("PLIRON_DEADARG", "1") {
        pt!(prof, cgu, "deadarg", abi::dead_args(ctx, st));
    }
    // `PLIRON_PHISIMP_EARLY=1` (opt-in): phisimp once before the passes
    // that pattern-match on constants. The inliner binds a callee's
    // parameters through block arguments, so until phisimp (five passes
    // further down) an inlined constant argument is not a constant to
    // instcombine, memcpyopt, constcopy or sroa-fwd.
    if pass_enabled("PLIRON_PHISIMP") && env_is("PLIRON_PHISIMP_EARLY", "1") {
        pt!(prof, cgu, "phisimp0", phisimp::run(ctx, st));
        pt!(prof, cgu, "domcheck:ps0", domcheck::run(ctx, st, "phisimp0"));
    }
    if pass_enabled("PLIRON_INSTCOMBINE") {
        pt!(prof, cgu, "instcombine", instcombine::run(ctx, st));
        pt!(
            prof,
            cgu,
            "domcheck:ic",
            domcheck::run(ctx, st, "instcombine")
        );
        dumpfn(ctx, st, "instcombine");
    }
    // `PLIRON_SROA_PRE_MC` (default off): `=1` runs `sroa::run` once
    // before `memcpyopt` (plus the regular pass below); `=2` skips the
    // regular pass. Strictly dominates `PLIRON_INLINE_SIMP=1,PARTS=2` on
    // held-out instructions, compiler instructions, and `.text` size.
    let sroa_pre_mc = env_get("PLIRON_SROA_PRE_MC");
    if pass_enabled("PLIRON_SROA") && matches!(sroa_pre_mc, Some("1" | "2")) {
        pt!(prof, cgu, "sroa-pre", sroa::run(ctx, st));
        pt!(prof, cgu, "domcheck:sp", domcheck::run(ctx, st, "sroa-pre"));
    }
    if pass_enabled("PLIRON_MEMCPYOPT") {
        pt!(prof, cgu, "memcpyopt", memcpyopt::run(ctx, st));
        pt!(
            prof,
            cgu,
            "domcheck:mc",
            domcheck::run(ctx, st, "memcpyopt")
        );
        dumpfn(ctx, st, "memcpyopt");
    }
    if pass_enabled("PLIRON_CONSTLOAD") && pass_enabled("PLIRON_CONSTCOPY") {
        pt!(prof, cgu, "constcopy", constload::forward_copies(ctx, st));
        pt!(prof, cgu, "domcheck:cc", domcheck::run(ctx, st, "constcopy"));
        dumpfn(ctx, st, "constcopy");
    }
    if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_SROA_FWD") {
        pt!(prof, cgu, "sroa-fwd", sroa::forward(ctx, st));
        pt!(prof, cgu, "domcheck:sf", domcheck::run(ctx, st, "sroa-fwd"));
        dumpfn(ctx, st, "sroa-fwd");
    }
    // `PLIRON_PTRFWD=1` (opt-in): scalar pointer-slot forwarding (mem2reg).
    // `PLIRON_SCALAR_M2R=1` (opt-in): also promotes scalar integer slots.
    // `PLIRON_PTRFWD_POS=pre|post|both` selects placement (default `post`).
    if (env_is("PLIRON_PTRFWD", "1") || env_is("PLIRON_SCALAR_M2R", "1"))
        && matches!(env_get("PLIRON_PTRFWD_POS"), Some("pre" | "both"))
    {
        let n = pt!(prof, cgu, "ptrfwd-pre", ptrfwd::run(ctx, st));
        if n > 0 {
            pt!(prof, cgu, "domcheck:pf0", domcheck::run(ctx, st, "ptrfwd-pre"));
        }
    }
    if pass_enabled("PLIRON_PHISIMP") {
        pt!(prof, cgu, "phisimp", phisimp::run(ctx, st));
        pt!(prof, cgu, "domcheck:ps", domcheck::run(ctx, st, "phisimp"));
        dumpfn(ctx, st, "phisimp");
    }
    // `PLIRON_CONSTCOPY2`: `forward_copies` again now that phisimp has
    // replaced the block arguments the inliner bound callee parameters
    // through. A row of a constant table selected by an inlined callee's
    // constant argument (blake3's `MSG_SCHEDULE[round]`, `round` inlined
    // seven times) has a constant address only from here on; the first
    // run saw `gep(table, param)`. sroa rescues the native build by
    // splitting the row copy into word loads, but 4-byte `usize` pieces
    // stay whole under `PLIRON_SROA_FRAGCOPY`, and wasm kept the copy,
    // 112 index loads and their bounds checks (5088 instructions for
    // `compress_in_place` against LLVM's 2106).
    if pass_enabled("PLIRON_CONSTLOAD")
        && pass_enabled("PLIRON_CONSTCOPY")
        && env_is("PLIRON_CONSTCOPY2", "1")
    {
        pt!(prof, cgu, "constcopy2", constload::forward_copies(ctx, st));
        pt!(prof, cgu, "domcheck:cc2", domcheck::run(ctx, st, "constcopy2"));
    }
    // Run ahead of sroa: its `copyable_arg` check consults `st.nowrite`
    // and `st.nocapture` to decide which call args can take a fresh copy.
    if pass_enabled("PLIRON_NOWRITE") {
        pt!(prof, cgu, "nowrite", nowrite::run(ctx, st));
    }
    if pass_enabled("PLIRON_NOCAP") {
        pt!(prof, cgu, "nocap", nocapture::run(ctx, st));
    }
    // `PLIRON_BYVALHOME=1`: a by-value argument copy of a local becomes
    // the local itself (memcpyopt::try_byval); the local then stays one
    // stack object through sroa (`State::homes`). After phisimp (no block
    // args carry the local's address) and nocap (the home's other call
    // operands must be non-captured).
    if pass_enabled("PLIRON_SROA") && env_is("PLIRON_BYVALHOME", "1") {
        pt!(prof, cgu, "byvalhome", memcpyopt::run_byval(ctx, st));
        pt!(prof, cgu, "domcheck:bv", domcheck::run(ctx, st, "byvalhome"));
    }
    // `PLIRON_MEMCPYOPT_SRCFWD=1`: temps that only copy an unaliased
    // param read the param (memcpyopt::run_srcfwd). After phisimp (an
    // inlined callee's params no longer go through block args) and nocap
    // (the param's call operands must be non-captured).
    if pass_enabled("PLIRON_MEMCPYOPT") {
        pt!(prof, cgu, "srcfwd", memcpyopt::run_srcfwd(ctx, st));
    }
    // `PLIRON_IPOHEAT=1` (opt-in): propagate CGU-local static call
    // frequency for sroa's movewhole frequency weighting. After the inline
    // rounds (the graph is mostly final) and immediately before its only
    // consumer; later devirt can only add edges this run did not see, an
    // under-estimate in the conservative direction for a profitability input.
    if env_is("PLIRON_IPOHEAT", "1") {
        pt!(prof, cgu, "ipoheat", pliron_ir_opt::ipoheat::run(ctx, st));
    }
    if pass_enabled("PLIRON_SROA") && sroa_pre_mc != Some("2") {
        pt!(prof, cgu, "sroa", sroa::run(ctx, st));
        pt!(prof, cgu, "domcheck:sroa", domcheck::run(ctx, st, "sroa"));
        dumpfn(ctx, st, "sroa");
    }
    if pass_enabled("PLIRON_CONSTLOAD") {
        pt!(prof, cgu, "constload", constload::run(ctx, st));
        pt!(
            prof,
            cgu,
            "domcheck:cl",
            domcheck::run(ctx, st, "constload")
        );
        // Inlining + SROA make vtable pointers constant: call those slots
        // directly, inline them and clean up again (`PLIRON_DEVIRT=0` disables).
        // `PLIRON_DEVIRT_ROUNDS=<n>` (default 1): repeat the round while the
        // previous one found sites. A vtable can turn constant only after a
        // round's `phisimp2` + `constload2`: hashbrown's `&mut dyn FnMut`
        // probe callback inside an inlined `find`, whose environment then
        // stays in a stack slot that holds the looked-up key's address.
        let rounds = pliron_cfg::env_get("PLIRON_DEVIRT_ROUNDS").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1).max(1);
        for round in 0..rounds {
        if pass_enabled("PLIRON_DEVIRT") {
            // Profile guards on a pointer that is a constant by now.
            if round == 0 {
                pt!(prof, cgu, "icp-fold", pliron_ir_opt::devirt::fold_static(ctx, st));
            }
            let (sites, owners) = pt!(prof, cgu, "devirt", inline::devirt(ctx, st));
            if sites.is_empty() && round > 0 {
                break;
            }
            pt!(prof, cgu, "domcheck:dv", domcheck::run(ctx, st, "devirt"));
            grew |= !sites.is_empty();
            if !sites.is_empty() && pass_enabled("PLIRON_DEVIRT_INLINE") {
                // Passes since the inline rounds may have moved calls —
                // rebuild the adjacency fresh.
                adj = None;
                let d3 = pt!(
                    prof,
                    cgu,
                    "devirt-inline",
                    inline::run(
                        ctx,
                        st,
                        mode,
                        Some(&sites),
                        false,
                        Some(&owners),
                        &mut adj,
                    )
                );
                grew |= !d3.callers.is_empty();
                pt!(
                    prof,
                    cgu,
                    "domcheck:di",
                    domcheck::run(ctx, st, "devirt-inline")
                );
                // The cleanup tail only needs the bodies this round
                // touched: `owners` took the rewritten calls, `d3.callers`
                // the inlined code. Whole-module re-runs re-litigate
                // verdicts the head rounds already made on untouched
                // bodies — see `sroa::run_in` (tokenize's iterator state
                // went memory-resident, +12%, on CGU-partition luck).
                let mut touched = owners.clone();
                touched.extend(d3.callers.iter().cloned());
                if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_SROA_FWD") {
                    pt!(prof, cgu, "sroa-fwd2", sroa::forward_in(ctx, st, &touched));
                }
                if pass_enabled("PLIRON_PHISIMP") && pass_enabled("PLIRON_DEVIRT_PHI") {
                    pt!(prof, cgu, "phisimp2", phisimp::run_in(ctx, st, &touched));
                }
                if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_DEVIRT_SROA") {
                    pt!(prof, cgu, "sroa2", sroa::run_in(ctx, st, &touched));
                }
                if pass_enabled("PLIRON_DEVIRT_CL") {
                    pt!(prof, cgu, "constload2", constload::run_in(ctx, st, &touched));
                }
                dumpfn(ctx, st, if round == 0 { "devirt1" } else { "devirt2" });
            } else {
                break;
            }
        }
        }
    }
    // `PLIRON_REMARKS`: which promoted indirect-call targets were inlined.
    pliron_ir_opt::devirt::report(ctx, st);
    // The call graph is final after devirt-inline: every later pass only
    // deletes calls. Mark copies inlining left callerless now so the
    // whole tail (`nocap2`..`callgvn`, `dead_fns`' recounts) skips them.
    if st.earlydead {
        if st.deadfree {
            pt!(prof, cgu, "earlydead3-free", inline::free_dead(ctx, st).1);
        } else {
            pt!(prof, cgu, "earlydead3", inline::mark_dead_unopt(ctx, st));
        }
    }
    // Re-run capture inference now that devirt/constload have made
    // callee sets final: indirect calls through fn-ptr slots resolve to
    // `arg` edges, and params those callees don't keep go non-capturing.
    // The earlier run stays for sroa's `copyable_arg` check.
    // Ascent rules are monotone: only added bodies (inline), rewritten
    // call targets (devirt) or escaping copies can derive new captures;
    // without them the recompute is byte-identical to nocap1's.
    if pass_enabled("PLIRON_NOCAP") && (grew || !st.escape_copies.is_empty()) {
        pt!(prof, cgu, "nocap2", nocapture::run(ctx, st));
    }
    // IPO return-value attributes, after inlining/devirt so remaining
    // direct calls are the final set. `nnret` is consumed at lowering
    // (nonnull call results feed jumpthread); `retarg` folds call
    // results to the returned argument in place.
    if pass_enabled("PLIRON_NNRET") {
        pt!(prof, cgu, "nnret", nnret::run(ctx, st));
    }
    if pass_enabled("PLIRON_RETARG") {
        pt!(prof, cgu, "retarg", retarg::run(ctx, st));
        pt!(prof, cgu, "domcheck:ra", domcheck::run(ctx, st, "retarg"));
    }
    // Provably-dead panic paths, on the canonical post-sroa IR (the
    // bounds check's slot indirections are gone by now): a callee whose
    // only unwind path is a dead bounds-check panic becomes nounwind
    // and its writes-only-on-nonreturn nowrite=Some(false) upgrades to
    // Some(true), which dead-callsite elim consumes. nounwind/nowrite
    // re-run so the summaries see the cleaned CFG.
    if pass_enabled("PLIRON_GUARDELIM") {
        pt!(prof, cgu, "guardelim", guardelim::run(ctx, st));
    }
    // nounwind2/nowrite2 exist to re-derive the summaries after
    // guardelim cleans panic CFGs and retarg rewrites calls; those are
    // deletions only (monotone rules => stale facts stay conservative),
    // so the only growth sources worth a re-run are the devirt window
    // (`grew`) plus sroa's escape copies adding stores/captures.
    // Constant-decided branches (bounds checks whose indices became
    // side-table constants in constload) survive the whole post-inline
    // mid-end otherwise: no pass after the inliner's `simplify_fn` folds
    // them, and the dead panic blocks poison the bottom-up scans below —
    // blake3's `compress_in_place` kept 343 of them (`MSG_SCHEDULE[round]`
    // with `round` a propagated constant), stayed may-unwind, and its
    // invoke in the fixed-16 `hash1` loop reached CLIF as a `try_call`
    // the unroller cannot walk. The sweep runs whenever a re-scan does.
    let rescan = grew || env_is("PLIRON_NOUNWIND2", "1");
    if rescan {
        pt!(prof, cgu, "constbr_ir", pliron_ir_opt::cleanup::sweep_const_branches(ctx, st));
    }
    // `PLIRON_INLINE_POSTSROA=1` (opt-in): re-run bottom-up inlining after
    // phisimp/srcfwd/sroa/constload/devirt/guardelim/constbr_ir have shrunk
    // callee bodies (append_text drops 479 -> 193 before srcfwd2), with
    // `touched`-only cleanup matching devirt-inline. Clears stale pre-SROA
    // `lean_discount` first so shrunk bodies are not double-discounted.
    if env_is("PLIRON_INLINE_POSTSROA", "1") {
        st.lean_discount.clear();
        adj = None;
        let dp = pt!(
            prof,
            cgu,
            "postsroa-inline",
            inline::run(ctx, st, mode, None, false, None, &mut adj)
        );
        if !dp.callers.is_empty() {
            grew = true;
            pt!(
                prof,
                cgu,
                "domcheck:psi",
                domcheck::run(ctx, st, "postsroa-inline")
            );
            let touched = dp.callers;
            if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_SROA_FWD") {
                pt!(prof, cgu, "sroa-fwd-ps", sroa::forward_in(ctx, st, &touched));
            }
            if pass_enabled("PLIRON_PHISIMP") && pass_enabled("PLIRON_DEVIRT_PHI") {
                pt!(prof, cgu, "phisimp-ps", phisimp::run_in(ctx, st, &touched));
            }
            if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_DEVIRT_SROA") {
                pt!(prof, cgu, "sroa-ps", sroa::run_in(ctx, st, &touched));
            }
            if pass_enabled("PLIRON_DEVIRT_CL") {
                pt!(prof, cgu, "constload-ps", constload::run_in(ctx, st, &touched));
            }
            pt!(
                prof,
                cgu,
                "constbr_ir-ps",
                pliron_ir_opt::cleanup::sweep_const_branches(ctx, st)
            );
            dumpfn(ctx, st, "postsroa-inline");
        }
    }
    if (pass_enabled("PLIRON_NOUNWIND") || cfg.coff_eh) && rescan {
        pt!(prof, cgu, "nounwind2", nounwind::run(ctx, st));
    }
    if pass_enabled("PLIRON_NOWRITE") && (grew || !st.escape_copies.is_empty()) {
        pt!(prof, cgu, "nowrite2", nowrite::run(ctx, st));
    }
    // `willreturn` on the final post-inline/devirt call set: callgvn
    // needs it to erase still-used dedups and to speculate hoists.
    if pass_enabled("PLIRON_WILLRETURN") {
        pt!(prof, cgu, "willreturn", willreturn::run(ctx, st));
    }
    // Cross-CGU contract facts: publish this CGU's emitted bodies so
    // a sibling CGU's calls to the same symbol see nocapture/nowrite/
    // nounwind/nnret/willreturn, and adopt facts for symbols this CGU
    // only declares — a foreign call binds an emitted copy the merged
    // fact was computed on. Runs ahead of callgvn, which reads
    // nowrite + willreturn, and lowering, which reads all five.
    if cfg.xfacts {
        match facts {
            FactsMode::Publish(ord) => {
                pt!(prof, cgu, "xfacts", st.facts_publish(ctx, ord));
            }
            FactsMode::Skip => {}
        }
    }
}

/// What [`iropt_tail`] adopts: ordinals `lo..ord` (`all`: every other
/// ordinal, `PLIRON_XFACTS_ALL`), and with `digest` the digest of what it
/// read (`State::facts_adopt_digest`, for the CGU tier's key B check).
#[derive(Clone, Copy)]
pub(crate) struct Adopt {
    pub(crate) lo: u32,
    pub(crate) ord: u32,
    pub(crate) all: bool,
    pub(crate) digest: bool,
}

/// The post-facts tail: adopt (when `adopt`), dead-call elim +
/// readonly dedup + loop-call hoist, the xor idiom fold, and the
/// lowering-side flag scan + dead-fn sweep.
// r[impl iropt.order.steps]
pub(crate) fn iropt_tail(
    ctx: &mut Context,
    st: &mut State,
    prof: &SelfProfilerRef,
    cgu: &str,
    _cfg: &CrateCfg,
    adopt: Option<Adopt>,
) -> Option<Vec<u8>> {
    // The passes below that re-run on adopted facts key on
    // `adopt_ord.is_some()`: every caller that adopts does it here.
    // Unconditional: an adopt made before this point would leave the
    // reruns below off (`adopt` None) or adopt twice.
    assert!(!st.facts_adopted, "{cgu}: facts adopted ahead of iropt_tail: its post-adopt reruns key on its own adopt");
    let adopt_ord = adopt.map(|a| (a.ord, a.all));
    let digest = match adopt {
        Some(a) if a.all => {
            pt!(prof, cgu, "xfacts-adopt", st.facts_adopt_all(ctx, a.ord));
            None
        }
        Some(a) if a.digest => Some(pt!(prof, cgu, "xfacts-adopt", st.facts_adopt_digest(ctx, a.lo, a.ord))),
        Some(a) => {
            pt!(prof, cgu, "xfacts-adopt", st.facts_adopt_since(ctx, a.lo, a.ord));
            None
        }
        None => None,
    };
    // `PLIRON_NOCAP3=1`: re-run capture inference with the adopted
    // verdicts seeded, so a param handed to a cross-CGU callee that keeps
    // nothing (e.g. `grow_one`) comes out non-capturing here too. Only
    // when an adopted set is non-empty: otherwise the recompute equals
    // nocap2's.
    if adopt_ord.is_some()
        && (env_is("PLIRON_NOCAP3", "1") || env_is("PLIRON_NOCAPSUM", "1"))
        && pass_enabled("PLIRON_NOCAP")
        && st.funcs.iter().any(|(s, f)| {
            !pliron_ir_opt::has_body(ctx, f.op) && st.nocapture.get(s).is_some_and(|v| !v.is_empty())
        })
    {
        pt!(prof, cgu, "nocap3", nocapture::run(ctx, st));
    }
    // `PLIRON_MEMCPYOPT_SRCFWD=1` again: adopt + nocap3 may have shown a
    // param's cross-CGU callees keep nothing.
    if adopt_ord.is_some() && pass_enabled("PLIRON_MEMCPYOPT") {
        dumpfn(ctx, st, "srcfwd2");
        pt!(prof, cgu, "srcfwd2", memcpyopt::run_srcfwd(ctx, st));
    }
    if pass_enabled("PLIRON_MEMCPYOPT") && env_is("PLIRON_MEMSET_FWD", "1") {
        pt!(prof, cgu, "memset_fwd", memcpyopt::run_memset_fwd(ctx, st));
    }
    // `PLIRON_SROA_TAILSPLIT=1`: re-split allocas that deferred on a
    // bodiless-callee pin — adopt + nocap3 may have proven the pin
    // nonretaining, turning the `pin_a` fallback into a synced promote.
    // bench/sieve's `Vec<bool>` alloca was pinned by cross-CGU
    // `extend_with`/`Drop::drop` calls, reloading ptr+len in the
    // marking loop; nocapture on those callees frees it.
    if env_is("PLIRON_SROA_TAILSPLIT", "1") && pass_enabled("PLIRON_SROA") {
        let n = pt!(prof, cgu, "sroa3", sroa::retry_deferred(ctx, st));
        if n > 0 {
            pt!(prof, cgu, "domcheck:sroa3", domcheck::run(ctx, st, "sroa3"));
        }
    }
    // `PLIRON_PTRFWD=1` (opt-in): scalar pointer-slot forwarding (mem2reg)
    // ahead of `h2s` so pointers flowing through `Option`/`NonNull` carrier
    // allocas become SSA values (`PLIRON_PTRFWD_POS=pre|post|both`, default `post`).
    // `PLIRON_SCALAR_M2R=1` (opt-in): also promotes scalar integer slots.
    if (env_is("PLIRON_PTRFWD", "1") || env_is("PLIRON_SCALAR_M2R", "1"))
        && matches!(env_get("PLIRON_PTRFWD_POS"), None | Some("post" | "both"))
    {
        let n = pt!(prof, cgu, "ptrfwd", ptrfwd::run(ctx, st));
        if n > 0 {
            pt!(prof, cgu, "domcheck:pf", domcheck::run(ctx, st, "ptrfwd"));
        }
    }
    // `PLIRON_IR_SCCP=1` (opt-in): sparse conditional constant propagation +
    // correlated pure-phi-cond edge threading ahead of `h2s`.
    if env_is("PLIRON_IR_SCCP", "1") {
        let n = pt!(prof, cgu, "sccp", sccp::run(ctx, st));
        if n > 0 {
            pt!(prof, cgu, "domcheck:sccp", domcheck::run(ctx, st, "sccp"));
            // Dead calls eliminated by SCCP (e.g. `grow_one(&mut vec)`) may
            // un-escape struct/scalar slots; re-forward them so `h2s` can see
            // the direct `__rust_alloc` -> `__rust_dealloc` pairing.
            if env_is("PLIRON_H2S", "1") {
                if pass_enabled("PLIRON_SROA") && pass_enabled("PLIRON_SROA_FWD") {
                    pt!(prof, cgu, "sroa-fwd:sccp", sroa::forward(ctx, st));
                }
                if env_is("PLIRON_PTRFWD", "1") || env_is("PLIRON_SCALAR_M2R", "1") {
                    pt!(prof, cgu, "ptrfwd:sccp", ptrfwd::run(ctx, st));
                }
                pt!(prof, cgu, "phisimp:sccp", phisimp::run(ctx, st));
                pt!(prof, cgu, "sccp2", sccp::run(ctx, st));
                pt!(
                    prof,
                    cgu,
                    "clean:sccp",
                    pliron_ir_opt::cleanup::clean_all(ctx, st)
                );
            }
        }
        dumpfn(ctx, st, "sccp");
    }
    // `PLIRON_H2S=1` (opt-in): promote constant-size, non-escaping
    // `__rust_alloc` / `__rust_alloc_zeroed` paired with matching
    // `__rust_dealloc` calls in the same function to entry-block allocas.
    if env_is("PLIRON_H2S", "1") {
        let n = pt!(prof, cgu, "h2s", h2s::run(ctx, st));
        if n > 0 {
            pt!(
                prof,
                cgu,
                "constbr_ir:h2s",
                pliron_ir_opt::cleanup::sweep_const_branches(ctx, st)
            );
            pt!(prof, cgu, "domcheck:h2s", domcheck::run(ctx, st, "h2s"));
        }
    }
    // Dead-call elim + readonly call dedup + loop-call hoist, on the
    // final post-inline call set.
    if pass_enabled("PLIRON_CALLGVN") {
        pt!(prof, cgu, "callgvn", callgvn::run(ctx, st));
        pt!(prof, cgu, "domcheck:cg", domcheck::run(ctx, st, "callgvn"));
    }
    // `acc ^= inv` loop idiom: a hoisted call's result feeding only
    // an even-count xor recurrence leaves the loop a no-op -- erase
    // it, then re-run callgvn so the now-unused call dies too.
    if pass_enabled("PLIRON_XORIDEM") {
        // callgvn2 exists only to sweep the calls a xoridem fold
        // deadened; with zero folds the re-run is byte-identical.
        let xn = pt!(prof, cgu, "xoridem", xoridem::run(ctx, st));
        if xn > 0 && pass_enabled("PLIRON_CALLGVN") {
            pt!(prof, cgu, "callgvn2", callgvn::run(ctx, st));
            pt!(
                prof,
                cgu,
                "domcheck:cg2",
                domcheck::run(ctx, st, "callgvn2")
            );
        }
    }
    // switch -> x*s + b + corr[x] (the corsix lookup-table-correction
    // scheme): almost-linear switch results get a narrow correction-table
    // load instead of a br_table jump.
    if env_is("PLIRON_LUTCORR", "1") {
        dumpfn(ctx, st, "pre-lutcorr");
        pt!(prof, cgu, "lutcorr", lutcorr::run(ctx, st));
        pt!(prof, cgu, "domcheck:lc", domcheck::run(ctx, st, "lutcorr"));
    }
    pliron_clif_lower::scan::pass_flags(st);
    if pass_enabled("PLIRON_DEADFN") {
        inline::dead_fns(ctx, st);
    }
    pliron_ir_opt::irstat::report(ctx, st, "final");
    digest
}

/// Post-iropt: the `*iropt*` timing line, the `PLIRON_DUMP_OPT` print,
/// then CLIF lowering (native object or wasm module).
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_b(
    ctx: lower::CtxSlot<'_>,
    st: &mut State,
    module: Ptr<Operation>,
    name: &str,
    cfg: &CrateCfg,
    host: &dyn lower::Host,
    ir: String,
    lto_ir: Option<Vec<u8>>,
    iropt: std::time::Duration,
) -> Finished {
    pliron_cfg::trace("*iropt*", iropt.as_secs_f64() * 1e3, name);
    // `PLIRON_DBGCOMPACT=1` (`-g`): drop the source locations that no op,
    // decl or piece names any more (most of what inlining made) before
    // lowering holds the table for the rest of the CGU's life.
    if st.dbg.is_some() && env_is("PLIRON_DBGCOMPACT", "1") {
        let (a, b) = pliron_ir_opt::dbg::compact(ctx.get(), st, module);
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::dbg", "dbgcompact {name}: {a} -> {b} locations");
        }
    }
    if env_set("PLIRON_DUMP_OPT") && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::dump", "==== {name} (optimized) ====\n{}", print_ir(ctx.get(), module))
    }
    // `PLIRON_XCGU_OUTCOME=<path>` (measurement-only): the call graph is
    // final here (the last `dead_fns` ran at the iropt tail); classify
    // every copy instance and append its row before lowering consumes
    // the context. Parallel workers serialize on the write mutex.
    if let Some(path) = env_get("PLIRON_XCGU_OUTCOME")
        && st.xcgu_out.is_some()
    {
        let rows = pliron_ir_opt::xcguout::report_rows(ctx.get(), st);
        if !rows.is_empty() {
            use std::io::Write;
            static W: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _g = W.lock().unwrap();
            let p = format!("{path}.{}", std::process::id());
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = f.write_all(rows.as_bytes());
            }
        }
    }
    let obj = if cfg.target.is_wasm() {
        wasm::lower_to_wasm_clif(ctx, st, host, name, &cfg.wasm_features, cfg.unwind)
    } else {
        lower::lower_to_object_with_eh(
            cfg.unwind,
            cfg.emit_eh,
            cfg.hot,
            ctx,
            st,
            cfg.isa.clone().expect("native isa"),
            name,
            host,
        )
    };
    let asm = std::mem::take(&mut st.asm);
    Finished { obj, ir, asm, lto_ir }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assign_zigzag_ordinals_matches_rustc_order() {
        assert!(assign_zigzag_ordinals(Vec::new()).is_empty());

        let m1 = assign_zigzag_ordinals(vec!["c0".to_string()]);
        assert_eq!(m1["c0"], 1);

        let m2 = assign_zigzag_ordinals(vec!["c0".to_string(), "c1".to_string()]);
        assert_eq!((m2["c0"], m2["c1"]), (1, 2));

        let m3 = assign_zigzag_ordinals(vec!["c0".to_string(), "c1".to_string(), "c2".to_string()]);
        assert_eq!((m3["c0"], m3["c2"], m3["c1"]), (1, 2, 3));

        let names: Vec<String> = (0..16).map(|i| format!("cgu.{i:02}")).collect();
        let m16 = assign_zigzag_ordinals(names);
        let mut by_ord: Vec<(u32, &str)> = m16.iter().map(|(k, &v)| (v, k.as_str())).collect();
        by_ord.sort_unstable();
        let got: Vec<&str> = by_ord.into_iter().map(|(_, k)| k).collect();
        assert_eq!(
            got,
            vec![
                "cgu.00", "cgu.15", "cgu.01", "cgu.14",
                "cgu.02", "cgu.13", "cgu.03", "cgu.12",
                "cgu.04", "cgu.11", "cgu.05", "cgu.10",
                "cgu.06", "cgu.09", "cgu.07", "cgu.08",
            ]
        );
    }
}
