//! The per-function CLIF optimization pipeline as data.
//!
//! `DEFAULT` lists the steps in their baked order; `PLIRON_PIPELINE=a,b,c`
//! overrides selection and order by step `name` (bisect still applies —
//! env gates are bypassed since listing a step is the explicit request).
//! `Gate::Always` steps are correctness lowerings, not optimizations:
//! they run even under a custom pipeline, appended in table order.
// r[verify verify.diffcheck.modes]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::entity::{EntityRef, SecondaryMap};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, FuncRef, Function, Inst, InstructionData, Opcode, StackSlot, Value, ValueDef};
use cranelift_codegen::isa::{TargetFrontendConfig, TargetIsa};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use cranelift_module::FuncId;
use pliron::basic_block::BasicBlock;
use pliron::context::Ptr;
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::{bisect, bisect_count, config, env_set, reads_begin, trace};
use crate::*;

/// Widest x64 vector register class the backend may use (128/256/512).
/// Mirrors the vendored `isa::x64::WIDE_VECTOR_BITS` — that static lives
/// behind cranelift's `x86` feature, which this noarch crate doesn't
/// build. The backend stores the same value into both (src/lib.rs).
pub static X64_WIDE_VECTOR_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(128);

pub fn x64_wide_bits() -> u32 {
    X64_WIDE_VECTOR_BITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Per-CGU pass categories, mirroring the `State::*` flags in the
/// rustc-coupled crate (set from `PLIRON_*` env at CGU start, forced off
/// at `-O0`). Steps gate on these to preserve that behavior.
#[derive(Default, Clone, Copy)]
pub struct FnFlags {
    pub jumpthread: bool,
    pub unreach: bool,
    pub peep: bool,
    pub tailmerge: bool,
    pub taildup: bool,
    pub tailrec: bool,
    pub loadfwd: bool,
    pub slot_dse: bool,
    pub dse: bool,
    pub indvars: bool,
    pub licm: bool,
    pub loopidiom: bool,
    pub loopvec: bool,
    pub bcheck: bool,
    pub slp: bool,
    /// `-g -O0`: slotprom leaves variable (keyed) slots in memory.
    pub keep_dbg_slots: bool,
}

#[derive(Clone, Copy)]
pub enum FlagId {
    Jumpthread,
    Unreach,
    Peep,
    Tailmerge,
    Taildup,
    Tailrec,
    Loadfwd,
    SlotDse,
    Dse,
    Indvars,
    Licm,
    Loopidiom,
    Loopvec,
    Bcheck,
    Slp,
}

impl FnFlags {
    /// The step-category switches from `PLIRON_<PASS>=0` (each on unless
    /// `=0`): the one place their names are read, by the backend
    /// (`pliron_clif_lower::scan::pass_flags`) and by `clif-check`, so a
    /// corpus replay under `PLIRON_JUMPTHREAD=0` runs what the backend
    /// runs. `keep_dbg_slots` is a compile option, not a switch: false.
    pub fn from_env() -> FnFlags {
        use pliron_cfg::pass_enabled as on;
        FnFlags {
            jumpthread: on("PLIRON_JUMPTHREAD"),
            unreach: on("PLIRON_UNREACH"),
            peep: on("PLIRON_PEEP"),
            tailmerge: on("PLIRON_TAILMERGE"),
            taildup: on("PLIRON_TAILDUP"),
            tailrec: on("PLIRON_TAILREC"),
            loadfwd: on("PLIRON_LOADFWD"),
            slot_dse: on("PLIRON_SLOT_DSE"),
            dse: on("PLIRON_DSE"),
            indvars: on("PLIRON_INDUCT"),
            licm: on("PLIRON_LICM"),
            loopidiom: on("PLIRON_IDIOM"),
            loopvec: on("PLIRON_VEC"),
            bcheck: on("PLIRON_BCHECK"),
            slp: on("PLIRON_SLP"),
            keep_dbg_slots: false,
        }
    }

    fn get(&self, id: FlagId) -> bool {
        match id {
            FlagId::Jumpthread => self.jumpthread,
            FlagId::Unreach => self.unreach,
            FlagId::Peep => self.peep,
            FlagId::Tailmerge => self.tailmerge,
            FlagId::Taildup => self.taildup,
            FlagId::Tailrec => self.tailrec,
            FlagId::Loadfwd => self.loadfwd,
            FlagId::SlotDse => self.slot_dse,
            FlagId::Dse => self.dse,
            FlagId::Indvars => self.indvars,
            FlagId::Licm => self.licm,
            FlagId::Loopidiom => self.loopidiom,
            FlagId::Loopvec => self.loopvec,
            FlagId::Bcheck => self.bcheck,
            FlagId::Slp => self.slp,
        }
    }
}

/// Counts accumulated across functions for the `PLIRON_STATS` summary.
#[derive(Default, Clone)]
pub struct Stats {
    pub threaded: usize,
    pub dead_params: usize,
    pub dominated_folds: usize,
    pub unreached: usize,
    pub peeped: usize,
    pub merged: usize,
    pub dupd: usize,
    pub forwarded: usize,
    pub slot_dse: usize,
    /// Wall time per step name, summed over functions; printed under
    /// `PLIRON_TIMING`.
    pub timing: FxHashMap<&'static str, std::time::Duration>,
    /// Per step, only under step timing (`clif-check bench`,
    /// `PLIRON_TIMING`): functions it ran on, functions it changed, and
    /// the time it spent on the functions it left unchanged — what a
    /// tighter gate or a dropped repeat round would save, and for how
    /// little effect (relax caps its `simplify` at two rounds on the
    /// same kind of table: later rounds changed <0.1% for ~25% of the
    /// optimiser's time).
    pub effect: FxHashMap<&'static str, (u32, u32, std::time::Duration)>,
    /// Per step: runs that came after a no-effect run of the same family
    /// with nothing changed in between (a skippable repeat), how many of
    /// those changed the function anyway, and their time.
    pub repeat: FxHashMap<&'static str, (u32, u32, std::time::Duration)>,
    /// How often the shared `Analysis` slot rebuilt each structural
    /// analysis — the granularity-split scoreboard.
    pub cfg_builds: usize,
    pub dt_builds: usize,
    pub la_builds: usize,
    pub cfg_ns: u64,
    pub dt_ns: u64,
    pub la_ns: u64,
}

/// PLIRON_MCPROF instrumentation: ns spent in stepcache pipeline
/// lookup/store across all threads (temporary diagnostics).
pub static MC_LOOKUP_T: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static MC_STORE_T: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Hit-path component breakdown (same PLIRON_MCPROF gate): key hashing
// split into fnh/cur, disk read, postcard decode, variant apply.
pub static HK_FNH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_CUR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_DECODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_APPLY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_HASHBYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Pre-lookup setup timings: work `run_pipeline`/`run_steps` does
/// before the cache lookup — paid on hits as well as misses.
pub static HK_INSTREGION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_SCOPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HK_ENTRYKILLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Add `t0`'s elapsed ns to `ctr` when profiling is on. Cheap no-op
/// otherwise — the Option is None and the branch predicts.
pub fn hk_add(ctr: &std::sync::atomic::AtomicU64, t0: Option<std::time::Instant>) {
    if let Some(t) = t0 {
        ctr.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}
pub fn hk_t0() -> Option<std::time::Instant> {
    crate::config::env_is("PLIRON_MCPROF", "1").then(std::time::Instant::now)
}

impl Stats {
    pub fn merge(&mut self, o: &Self) {
        self.threaded += o.threaded;
        self.dead_params += o.dead_params;
        self.dominated_folds += o.dominated_folds;
        self.unreached += o.unreached;
        self.peeped += o.peeped;
        self.merged += o.merged;
        self.dupd += o.dupd;
        self.forwarded += o.forwarded;
        self.slot_dse += o.slot_dse;
        self.cfg_builds += o.cfg_builds;
        self.dt_builds += o.dt_builds;
        self.la_builds += o.la_builds;
        self.cfg_ns += o.cfg_ns;
        self.dt_ns += o.dt_ns;
        self.la_ns += o.la_ns;
        for (n, d) in &o.timing {
            *self.timing.entry(n).or_default() += *d;
        }
        for (n, &(r, f, d)) in &o.effect {
            let e = self.effect.entry(n).or_default();
            e.0 += r;
            e.1 += f;
            e.2 += d;
        }
        for (n, &(r, f, d)) in &o.repeat {
            let e = self.repeat.entry(n).or_default();
            e.0 += r;
            e.1 += f;
            e.2 += d;
        }
    }
}

/// Everything a step needs beyond `&mut Function`.
/// An empty `Pipe::const_tables` for embedders without data access.
pub static EMPTY_TABLES: std::sync::LazyLock<FxHashMap<u32, std::sync::Arc<[u8]>>> =
    std::sync::LazyLock::new(FxHashMap::default);
/// An empty `Pipe::region_nn`.
pub static EMPTY_RNN: std::sync::LazyLock<FxHashMap<Value, Vec<Ptr<BasicBlock>>>> =
    std::sync::LazyLock::new(FxHashMap::default);

pub struct Pipe<'a> {
    pub clctx: &'a mut Context,
    /// Bytes of small immutable, relocation-free data objects by
    /// `DataId` index (the `UserExternalName` index of a `symbol_value`):
    /// constant tables passes may read (`bytescan`). Empty when unknown.
    pub const_tables: &'a FxHashMap<u32, std::sync::Arc<[u8]>>,
    /// Region-scoped non-null facts (see `jumpthread::RegionNN`): CLIF
    /// value -> the inlined regions inside which it is non-null.
    pub region_nn: &'a FxHashMap<Value, Vec<Ptr<BasicBlock>>>,
    pub isa: &'a dyn TargetIsa,
    pub fname: &'a str,
    pub func_id: FuncId,
    pub nonnull: &'a mut FxHashSet<Value>,
    /// rustc's load ranges and no-wrap flags (`vfacts`).
    pub vfacts: &'a mut crate::vfacts::VFacts,
    pub derived: &'a mut VMap<Value>,
    pub frozen: &'a mut FxHashMap<Value, u64>,
    pub noalias: &'a mut FxHashSet<Value>,
    /// The subset of `noalias` whose claim is region-scoped (clone args
    /// seeded from `region_frozen`/`region_noalias`): valid only inside
    /// the clone's region, so `isolated*` must not treat them as
    /// function-wide unreachable.
    pub scoped_na: &'a mut FxHashSet<Value>,
    pub deref: &'a mut FxHashMap<Value, (u64, bool)>,
    pub nowrite: &'a FxHashMap<FuncRef, bool>,
    pub call_frozen: &'a FxHashMap<FuncRef, u64>,
    /// Callees that can't unwind; any other plain call may unwind to the
    /// caller, exposing memory the caller can see (dse).
    pub nounwind: &'a FxHashSet<FuncRef>,
    pub scoped: &'a FxHashMap<Inst, Ptr<BasicBlock>>,
    pub invariant: &'a FxHashSet<Inst>,
    pub operand_frozen: &'a mut FxHashMap<Value, Vec<(u64, Ptr<BasicBlock>)>>,
    /// Dense "value may carry a fact" bitmask (`F_*`) — one
    /// `SecondaryMap` probe in `carry_one` gates the six hash-table
    /// lookups. Bits are only ever set, never cleared: a stale bit costs
    /// one wasted probe against a table that decides anyway.
    pub fact_bits: &'a mut SecondaryMap<Value, u8>,
    pub block_region: &'a FxHashMap<Block, Ptr<BasicBlock>>,
    /// PGO: CLIF block -> executed count (empty without PLIRON_PGO_USE).
    /// Loop passes scale budgets off it; `block_count` is the read path.
    pub prof: &'a FxHashMap<Block, u64>,
    pub region_parent: &'a pliron::cols::ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    /// Each lowered instruction's region (from `block_region`), taken when
    /// the pipeline starts. Block merges keep instruction identity but not
    /// block identity, so consumers derive block regions from this
    /// (`live_block_region`) instead of the stale `block_region`.
    pub inst_region: FxHashMap<Inst, Ptr<BasicBlock>>,
    /// `llvm.lifetime.{start,end}` markers as (slots, anchor inst,
    /// block, is_start). The operand pointer is resolved to slots at
    /// lowering/`Facts` time — by slotmerge's point in the pipeline the
    /// operand `Value` is typically dead, so it can't ride along.
    pub lifetimes: &'a mut Vec<(Vec<StackSlot>, Option<Inst>, Block, bool)>,
    /// `(survivor, original)` pairs from passes that re-materialize or
    /// replace a value without aliasing it (edgefwd's forwarder clones,
    /// the egraph's renames): the survivor computes the original's value,
    /// so facts keyed on the original (derived, non-null, noalias, frozen,
    /// deref) carry to it after the step (`carry_renames`), the way
    /// `carry_aliases` serves aliasing passes. brotli's byte-compare loop
    /// kept its zip niche test with the egraph on because edgefwd's clone
    /// of the stepped pointer had no inbounds mark.
    pub renames: Vec<(Value, Value, bool)>,
    /// Site-qualified non-null/derived facts (`jumpthread::SiteFacts`):
    /// where `carry_one`'s site rule refuses a plain carry, the fact is
    /// kept with the original's site and the null folds answer by
    /// dominance at the use.
    pub site_facts: jumpthread::SiteFacts,
    pub nocap: &'a FxHashMap<(Inst, u32), u64>,
    /// (call inst, arg index) pairs the callee never writes through at
    /// depth 0 (IPO `writefx` + rustc `readonly`): with the position's
    /// `nocap` certification, an isolated root handed only through such
    /// positions survives the call (`PLIRON_WRITEFX`, loadfwd).
    pub wclean: &'a FxHashSet<(Inst, u32)>,
    /// `PLIRON_SM_MARKFLOW`: end markers re-expressed at pipeline entry as
    /// kills on incoming edges, (slot, terminator, destination index) —
    /// they survive passes that delete the marker's block (see
    /// `slotmerge::entry_kills`).
    pub edge_kills: Vec<(StackSlot, Inst, u32)>,
    /// `-g`: variable slots' pieces (`dbglabel`), for slotprom.
    pub dbg_slots: &'a crate::dbglabel::DbgSlots,
    /// What a step may ask about the compilation target
    /// (`pliron_cfg::target`): architecture family, pointer width. The
    /// one place to ask; no step hardcodes a word size or a pointer type.
    pub target: crate::target::Target,
    /// Cranelift's ABI view (call convention, page size) for the steps
    /// that build libcall signatures. Its pointer width is `target`'s.
    pub tcfg: TargetFrontendConfig,
    pub simd: bool,
    pub cmp64: bool,
    pub has_eh: bool,
    pub flags: &'a FnFlags,
    /// `PLIRON_CLIF=<substr>` matched this function's name.
    pub dump: bool,
    /// `PLIRON_VERIFY=full` (or the verify-failure retry pass).
    pub verify_full: bool,
    /// `State::dead_unopt` marked this fn: callerless `xcgu_copies`
    /// member — emit with only the `Gate::Always` correctness
    /// lowerings (same bail class as `giant_max`).
    pub unopt: bool,
    /// A mutating step reported edits since `iconst128`'s reap last
    /// ran. `post_sweep`'s whole-function DCE+fold walks are gated on
    /// this — with nothing mutated they can only re-scan clean IR.
    pub since_reap: bool,
    /// `slotmerge` merged at least two disjoint-lifetime stack slots
    /// into one physical `StackSlot`. Pre-merge `operand_frozen` and
    /// `!invariant.load` facts on stack slots are no longer valid for
    /// the merged physical slot (e.g., `vecslotfwd` running `loadfwd2`
    /// after `slotmerge`).
    pub slots_merged: bool,
    pub stats: &'a mut Stats,
    /// Every `(d, w)` pair `carry_one` applied, in order — the
    /// stepcache's fact-delta record (replaying the pairs reproduces
    /// the inserts and lifetime rewrites exactly).
    pub carry_log: Vec<(Value, Value)>,
    /// Module-local `FuncId` index -> declared symbol name, covering
    /// every `UserExternalName{namespace:0, index}` this fn's params
    /// reference. The step cache hashes those indices by symbol so
    /// identical bodies in different CGUs (different local numbering)
    /// share keys, and remaps a replayed variant into the consumer's
    /// numbering. Empty outside a module context (clif-check, unit
    /// tests) or when symbols can't be resolved — variants then carry
    /// no names and only apply where the numbering is shared.
    pub uen_syms: &'a FxHashMap<u32, String>,
    /// Step currently executing, for debug attribution prints.
    pub cur_step: &'static str,
    /// Self-profile hook wired by `src/` to rustc's `sess.prof`: calling
    /// it starts a `generic_activity` event for the step; the returned
    /// guard records the interval when it drops. `None` in tests.
    /// Type-erased so this crate stays free of `rustc_private`.
    pub prof_hook: Option<&'a (dyn Fn(&'static str) -> Box<dyn Send + 'a> + 'a)>,
    /// Module-wide FuncId-indexed symbol table, for `PLIRON_CORPUS` name
    /// maps. Empty outside the real backend.
    pub fn_names: &'a [String],
    /// `PLIRON_CORPUS` only: every symbol the function names (callees and
    /// data, by the ids its text uses) and the bytes of the constant
    /// data among them, for the dump's `diffcheck-syms`/`diffcheck-data`
    /// headers. With them two builds' dumps of one function can be
    /// compared (`clif-check xcorpus`).
    pub corpus_syms: Option<&'a crate::diffcheck::Syms>,
}

impl Pipe<'_> {
    pub(crate) fn dump(&self, tag: &str) {
        if self.dump {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::dump", "==== clif {} after {tag} ====\n{}",
                    self.fname,
                    self.clctx.func.display()
                )
            } else {
                // Non-rustc embedders (cubecl's JIT) install no tracing
                // subscriber — write the dump straight to stderr.
                eprintln!(
                    "==== clif {} after {tag} ====\n{}",
                    self.fname,
                    self.clctx.func.display()
                );
            }
        }
    }
    fn log(&self, label: &str, k: usize) {
        if crate::config::tracing_on()
            && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
            && pliron_cfg::tracing_on()
        {
            if k > 0 {
                tracing::info!(target: "pliron::stats", "{label} {k} {}", self.fname);
            }
            // Per-rule counters (clifpeep `hit`), drained after every step
            // so a rule's hits are attributed to the step that ran it.
            for (name, hits) in clifpeep::take_rule_hits() {
                tracing::info!(target: "pliron::stats", "rule:{name} {hits} {} @{label}", self.fname);
            }
        }
    }
}

static CLIF_STEPS: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_CLIF_STEPS", "1"));

#[derive(Clone, Copy)]
// r[impl clif.step.gate]
pub enum Gate {
    /// Correctness lowering, not a knob — always runs.
    // r[impl clif.step.always]
    Always,
    /// `PLIRON_<V>` unset or `!= "0"`.
    Env(&'static str),
    /// `PLIRON_<V> == "1"` — opt-in.
    OptIn(&'static str),
    /// Per-CGU `State::*` category flag.
    Flag(FlagId),
    /// All must hold.
    All(&'static [Gate]),
}

/// Cheap function-shape facts used to skip steps that cannot apply to
/// the current function. One pass over the instructions computes all of
/// them; `Analysis::shape_bits` caches the result per IR version. Each
/// bit is a *necessary* condition for the steps that require it — never
/// sufficient, so the bits may over-report (a false `LOOPS` just runs a
/// pass that finds nothing).
pub mod shape {
    /// At least one CFG edge — a lone block with a self-edge counts:
    /// its edge still carries block-param args `sameargs` can fold.
    pub const MULTI: u32 = 1 << 0;
    /// A cycle exists — in any block linearization, every cycle contains
    /// an edge to a block at an earlier-or-equal position.
    pub const LOOPS: u32 = 1 << 1;
    /// A conditional terminator exists (`brif` or `br_table`) — required
    /// by anything that consumes branch conditions.
    pub const CONDBR: u32 = 1 << 2;
    /// A `br_table` exists specifically — the switch-shape passes.
    pub const SWITCH: u32 = 1 << 3;
    /// Any memory access: load/store, stack, atomic ops.
    pub const MEM: u32 = 1 << 4;
    /// Any call.
    pub const CALL: u32 = 1 << 5;
    /// `slp` seeds: a block with ≥2 notrap scalar stores of the same
    /// element size to one resolved base (every pack path — the
    /// consecutive-offset runs and xpack's `plan_store` — merges only
    /// same-base adjacent stores), or ≥2 same-opcode vectorizable insts
    /// (the xpack op-pair shape).
    pub const SLP: u32 = 1 << 6;
    /// Any integer div/rem — `divconst` rewrites the constant-divisor
    /// cases and loopvec treats the opcodes as side effects.
    pub const DIVREM: u32 = 1 << 7;
    /// A non-entry block declares at least one block param — the web/
    /// param transforms (`sameargs`/`webmerge`/`cparm`, jumpthread's
    /// `trivp`/`deadp`) only move edge args into and out of params; a
    /// function with none has nothing to merge or drop. Unreachable
    /// param'd blocks count: `deadp` cleans them too.
    pub const BPARAM: u32 = 1 << 8;
    /// An unconditional `jump` terminator exists — chain merging,
    /// forwarder bypass/folding, and the jump-plan paths only inspect
    /// `jump` predecessors.
    pub const JUMP: u32 = 1 << 9;
    /// At least one load-family inst — loadfwd's dataflow only ever
    /// produces forwards for loads; a load-free function can only have
    /// kills.
    pub const LOAD: u32 = 1 << 10;
    /// At least one store-family inst — DSE and dead-slot-store
    /// sweeps only remove stores.
    pub const STORE: u32 = 1 << 11;
    /// An `icmp` exists — `fold_null_tests`' null/sentinel folds all
    /// start from one (its `known()` operand test is finer, but the
    /// bit deliberately skips the per-arg walk).
    pub const TESTC: u32 = 1 << 12;
    /// More than one block — tail merge/dup, unreachable-block sweeps,
    /// and cross-block def-use passes need a second block to act on.
    pub const BLOCKS2: u32 = 1 << 13;
    /// A materialized constant exists (`iconst`/`f32const`/`f64const`/
    /// `f128const`/`vconst`) — `const_sweep`'s `eval`/`known` seeds and
    /// `constdedup`'s merge keys.
    pub const ICONST: u32 = 1 << 14;
    /// A stack slot is declared — `slotmerge` can merge slots no
    /// instruction references (dead decls carry no `MEM` inst).
    pub const SLOT: u32 = 1 << 15;
    /// The entry block has params (i.e. the function takes args) —
    /// `edgespec`'s `deadbits` zeroes demandless uses of any param,
    /// entry args included.
    pub const EPARAM: u32 = 1 << 16;
    /// An `i128`-typed value exists (inst result or block param) — the
    /// wide-integer sweeps (`wide128`/`wide128b`, `wide_minmax`,
    /// `i128id`) and `iconst128`'s `iconst.i128` legality sweep only
    /// act on them. Deliberately not in `CREATED`: ordinary rewrite
    /// passes can't mint an i128 type out of nothing — the steps that
    /// can (`vecslot`'s 16-byte const-load fold, `carrychain`, and the
    /// `loopversion`/`bcheck` wide guards) stamp it via `note_i128_mint`.
    /// Not in `ALL` either: it scans `dfg.values()` separately so the
    /// early-exit still fires on i128-free functions.
    pub const I128: u32 = 1 << 17;

    /// Bits an ordinary mutating step may introduce where none existed:
    /// edge shape (const-branch folds create `jump`s, block clones and
    /// rewrites create edges/blocks/back-edges), block params (clone
    /// or substitution paths), and constants (`iconst` materialization
    /// — which can in turn make an existing `icmp` a `TESTC` case).
    /// The inst-kind bits (`LOAD`/`STORE`/`MEM`/`CALL`/`SLOT`/`SLP`/
    /// `DIVREM`/`SWITCH`) and `EPARAM` are absent: cloning or rewriting
    /// can't produce an instruction kind the function never had, and the
    /// signature is fixed. Steps that *do* materialize a new inst kind
    /// (`slotprom`'s stack accesses, `loopidiom`/`clifpeep`'s libcalls,
    /// vectorizers) declare `creates_all` instead.
    pub const CREATED: u32 = MULTI | LOOPS | CONDBR | BPARAM | JUMP | TESTC | BLOCKS2 | ICONST;
    /// Every settable bit — `shape_of` early-exits its scan once all
    /// are proven, which happens quickly on large functions.
    pub const ALL: u32 = MULTI
        | LOOPS
        | CONDBR
        | SWITCH
        | MEM
        | CALL
        | SLP
        | DIVREM
        | BPARAM
        | JUMP
        | LOAD
        | STORE
        | TESTC
        | BLOCKS2
        | ICONST
        | SLOT
        | EPARAM;
}

/// Coarse mutation domains declared by `Step::effects`. Used by
/// `PLIRON_EFFECT_GATE` (default-off) to keep analyses valid across
/// steps that cannot disturb them (PoC: `loadfwd2` -> `loadfwd3`).
/// Every `Step` defaults to `effect::ALL` so under-declaring never
/// happens by accident; `PLIRON_EFFECT_CHECK=1` audits declared
/// masks without skipping.
pub mod effect {
    /// Blocks, edges, terminators, block params.
    pub const CFG: u32 = 1 << 0;
    /// Loads, stores, volatile/atomic/memory ops, alias/deref info.
    pub const MEM: u32 = 1 << 1;
    /// Pointer arithmetic, address expressions, stack/global addr.
    pub const ADDR: u32 = 1 << 2;
    /// Integer/float/vector constants (`iconst`, `fconst`, etc.).
    pub const CONST: u32 = 1 << 3;
    /// Loop headers, latches, preheaders, induction structure.
    pub const LOOP: u32 = 1 << 4;
    /// Stack slots (creation, merging, sizing, deletion).
    pub const SLOT: u32 = 1 << 5;
    /// Call instructions, callees, call-site attributes.
    pub const CALL: u32 = 1 << 6;
    /// Scalar value expressions, selects, compares, coldness hints.
    pub const VALUE: u32 = 1 << 7;
    /// Conservative default: may mutate any domain.
    pub const ALL: u32 = u32::MAX;
    /// Domains whose mutation can expose a new opportunity for
    /// `loadfwd` after `loadfwd2` ran idle.
    pub const LF_RELEVANT: u32 = CFG | MEM | ADDR | CONST | SLOT | CALL;
}

/// An `i128`-typed value exists (inst result or block param) — the
/// necessary condition for the wide-integer sweeps and `iconst.i128`
/// legality.
pub(crate) fn has_i128(func: &Function) -> bool {
    func.dfg
        .values()
        .any(|v| func.dfg.value_type(v) == cranelift_codegen::ir::types::I128)
}

/// `shape::I128` after a step that *can* mint an i128 value
/// (`vecslot`'s 16-byte const-load fold, `carrychain`, the
/// `loopversion`/`bcheck` wide guards) actually fired. `creates`
/// can't express this — `bump` unions it on every run, fired or not —
/// so the rescan pays `O(values)` only when the mint possibly ran.
fn note_i128_mint(p: &Pipe, an: &mut Analysis, fired: bool) {
    if fired
        && an.fshape.is_some_and(|s| s & shape::I128 == 0)
        && has_i128(&p.clctx.func)
    {
        an.stamp_shape(shape::I128);
    }
}

/// `shape_of(func) & shape::TESTC != 0` (an `icmp` in the layout),
/// stopping at the first one instead of computing every bit.
pub(crate) fn has_testc(func: &Function) -> bool {
    func.layout.blocks().any(|b| {
        func.layout
            .block_insts(b)
            .any(|i| func.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::Icmp)
    })
}

/// Computes the `shape` bits in one pass over the function.
pub(crate) fn shape_of(func: &Function) -> u32 {
    use cranelift_codegen::ir::Opcode as Op;
    let mut bits = 0u32;
    if func.layout.num_blocks() > 1 {
        bits |= shape::BLOCKS2;
    }
    if !func.sized_stack_slots.is_empty() || !func.dynamic_stack_slots.is_empty() {
        bits |= shape::SLOT;
    }
    let entry = func.layout.entry_block();
    if entry.is_some_and(|e| func.dfg.num_block_params(e) > 0) {
        bits |= shape::EPARAM;
    }
    // Dense type scan — outside the block walk below so `shape::ALL`'s
    // early exit still fires on i128-free functions (the bit never
    // clears; a detached i128 value over-reports, which is safe).
    if has_i128(func) {
        bits |= shape::I128;
    }
    // Layout-order index per block for the back-edge test — dense by
    // block index, not hashed.
    let mut idx = vec![0u32; func.dfg.num_blocks()];
    for (i, b) in func.layout.blocks().enumerate() {
        idx[b.index()] = i as u32;
    }
    for (i, b) in func.layout.blocks().enumerate() {
        if bits & shape::ALL == shape::ALL {
            break;
        }
        if Some(b) != entry && func.dfg.num_block_params(b) > 0 {
            bits |= shape::BPARAM;
        }
        // (base, elem bytes) → store count: a pair in one group is the
        // cheap necessary shape for every store-pack path. Lazy: most
        // blocks have no stores at all, and two hashmaps per block was
        // ~10k empty allocs on megafunctions.
        let mut stores: Option<FxHashMap<(Value, u32), u32>> = None;
        // Same-op float-inst count → xpack op-pair seed. Integer dups are
        // excluded on purpose: two `iadd`s in a block is ambient pointer
        // arithmetic (every address computation), while float dups are
        // the unrolled-math shape xpack actually packs.
        let mut vecops: Option<FxHashMap<Op, u32>> = None;
        for inst in func.layout.block_insts(b) {
            let op = func.dfg.insts[inst].opcode();
            // `stack_addr` reports neither load nor store but marks a
            // slot the memory passes walk (slotprom/slotmerge).
            if op.can_load() {
                bits |= shape::MEM | shape::LOAD;
            }
            if op.can_store() {
                bits |= shape::MEM | shape::STORE;
            }
            if op == Op::StackAddr {
                bits |= shape::MEM;
            }
            if op.is_call() {
                bits |= shape::CALL;
            }
            match op {
                Op::Brif => bits |= shape::CONDBR,
                Op::BrTable => bits |= shape::CONDBR | shape::SWITCH,
                Op::Jump => bits |= shape::JUMP,
                Op::Sdiv | Op::Udiv | Op::Srem | Op::Urem => bits |= shape::DIVREM,
                // Any materialized constant — `constdedup` keys on the
                // float forms too, so the bit covers all of them (a
                // wider bit only ever makes a `needs` gate more
                // conservative, never unsound).
                Op::Iconst | Op::F32const | Op::F64const | Op::F128const | Op::Vconst => {
                    bits |= shape::ICONST
                }
                // `fold_null_tests` fires only on `icmp` tests where
                // `known()` resolves an operand to an `iconst` — any
                // `icmp` over-reports (no per-arg walk in `shape_of`)
                // but stays a sound necessary condition.
                Op::Icmp => bits |= shape::TESTC,
                Op::Store if bits & shape::SLP == 0 => {
                    let fl = func.dfg.mem_flags[func.dfg.insts[inst].memflags().unwrap()];
                    let args = func.dfg.inst_args(inst);
                    let val = func.dfg.resolve_aliases(args[0]);
                    let ty = func.dfg.value_type(val);
                    if fl.notrap() && !ty.is_vector() && matches!(ty.bytes(), 1 | 2 | 4 | 8) {
                        let base = crate::slp::base_off(func, args[1]).0;
                        let c = stores
                            .get_or_insert_with(FxHashMap::default)
                            .entry((base, ty.bytes()))
                            .or_insert(0);
                        *c += 1;
                        if *c >= 2 {
                            bits |= shape::SLP;
                        }
                    }
                }
                _ => {}
            }
            match op {
                Op::Fadd
                | Op::Fsub
                | Op::Fmul
                | Op::Fdiv
                | Op::Fmin
                | Op::Fmax
                | Op::Fneg
                | Op::Fabs
                | Op::Sqrt
                    if bits & shape::SLP == 0 =>
                {
                    let c = vecops
                        .get_or_insert_with(FxHashMap::default)
                        .entry(op)
                        .or_insert(0);
                    *c += 1;
                    if *c >= 2 {
                        bits |= shape::SLP;
                    }
                }
                _ => {}
            }
            // Vector-typed results (a function loopvec already rewrote)
            // leave scalar leftovers worth packing.
            if bits & shape::SLP == 0
                && func
                    .dfg
                    .inst_results(inst)
                    .first()
                    .is_some_and(|&r| func.dfg.value_type(r).is_vector())
            {
                bits |= shape::SLP;
            }
            if op.is_terminator() {
                let pool = &func.dfg.value_lists;
                for bc in func.dfg.insts[inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    bits |= shape::MULTI;
                    if idx[bc.block(pool).index()] <= i as u32 {
                        bits |= shape::LOOPS;
                    }
                }
            }
        }
    }
    bits
}

impl Gate {
    fn ok(&self, p: &Pipe) -> bool {
        match self {
            Gate::Always => true,
            Gate::Env(v) => config().enabled(v),
            Gate::OptIn(v) => config().is(v, "1"),
            Gate::Flag(id) => p.flags.get(*id),
            Gate::All(gs) => gs.iter().all(|g| g.ok(p)),
        }
    }
}

/// Hash of everything the structural analyses read: the layout block
/// sequence, each block's terminator identity, and its successors in
/// written order (jump-table and exception-table destinations
/// included). `O(blocks + edges)` to compute — far cheaper than the
/// bforest inserts `ControlFlowGraph::compute` pays per edge — so
/// `bump`/`invalidate` use it to decide whether a mutation changed the
/// CFG at all, keeping cfg/dt/la alive across value-only rewrites.
fn edge_fp(func: &Function) -> u64 {
    use std::hash::Hasher;
    let mut h = rustc_hash::FxHasher::default();
    h.write_usize(func.dfg.num_blocks());
    for b in func.layout.blocks() {
        h.write_usize(b.index());
        if let Some(inst) = func.layout.last_inst(b) {
            h.write_usize(inst.index());
            for bc in func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                h.write_usize(bc.block(&func.dfg.value_lists).index());
            }
        }
    }
    h.finish()
}

/// Version-keyed cache of the analyses passes share. Owned by
/// `run_pipeline` (outside `Pipe`) so an `&Analysis` result and
/// `&mut Function` can be borrowed at once.
///
/// Entries are dropped when the pipeline bumps `ver` after a mutating
/// step, and passes that mutate mid-step call `invalidate()` at the same
/// places they previously recomputed. The drop is granular: cfg/dt/la
/// survive a bump whose `edge_fp` is unchanged (the step rewrote only
/// values/args), while the value-keyed caches always drop. Accessors
/// also assert the fingerprint — a read after an un-`invalidate`d
/// structural mutation panics instead of silently serving stale data.
#[derive(Default)]
// r[impl clif.analysis]
pub struct Analysis {
    ver: u64,
    /// Bumped only when a step reported or showed a change (`run_step`'s
    /// `fired`), unlike `ver`, which every mutating step bumps.
    pub eff_ver: u64,
    /// `change_ver` when `licm2` returned 0 with no size change.
    pub(crate) licm2_idle: Option<u64>,
    /// `change_ver` when `loadfwd2` returned 0 with no size change.
    pub(crate) lf2_idle: Option<u64>,
    /// Coarse `effect::*` bits OR'd from mutating steps that fired
    /// since `loadfwd2` ran idle (`None` once invalidated or unset).
    pub(crate) dirty_lf2: Option<u32>,
    /// Names of steps OR'd into `dirty_lf2` (populated only under
    /// `PLIRON_EFFECT_CHECK=1` for diagnostics).
    pub(crate) dirty_lf2_steps: Vec<&'static str>,
    /// Optional explicit effect bitmask overriding `k > 0` / `s.effects`
    /// for steps whose return value `k` carries "ran" semantics or that
    /// report finer per-run domain effects (`s_egraph`, which keeps
    /// returning `1` for `PLIRON_STATS` coverage denominators).
    /// `Some(0)` means the step did not mutate; cleared before every step.
    pub(crate) last_effects: Option<u32>,
    /// `change_ver` when `licm`, `webmerge`, or `memcmpk` returned 0 with
    /// no size change (`PLIRON_REPEAT_GATE=1` skips their exact second
    /// round while `change_ver` is unchanged).
    pub(crate) licm_idle: Option<u64>,
    pub(crate) webmerge_idle: Option<u64>,
    pub(crate) memcmpk_idle: Option<u64>,
    pub(crate) change_ver: u64,
    /// Per step family (the step name without its round suffix: `dse2`
    /// -> `dse`), the `eff_ver` at which a member last ran without effect.
    pub idle_at: FxHashMap<&'static str, u64>,
    /// `edge_fp` of the function state `cfg` describes; `Some` iff
    /// `cfg` is `Some`. Replaces the old `num_insts` fingerprint:
    /// inst count changes on value-only rewrites that leave the CFG
    /// intact, while this catches every edge/block/terminator change.
    cfg_fp: Option<u64>,
    /// `cfg`/`dt`/`la` may describe a pre-bump IR state — the edge
    /// fingerprint is checked at the next read, not per `bump`, so a
    /// run of mutating steps between cfg consumers pays one walk total.
    cfg_dirty: bool,
    cfg: Option<ControlFlowGraph>,
    dt: Option<DominatorTree>,
    la: Option<LoopAnalysis>,
    /// Recycled analysis shells. `clear` moves the live instances here
    /// so the next rebuild's `compute` reuses their backing storage
    /// (bforest node pools, postorder/worklist Vecs) instead of
    /// regrowing from empty — ~60 CFG/DT rebuilds per corpus function
    /// was a measurable allocator leaf.
    spare_cfg: Option<ControlFlowGraph>,
    spare_dt: Option<DominatorTree>,
    spare_la: Option<LoopAnalysis>,
    /// Materialization counts, merged into `Stats` at pipeline end.
    pub(crate) cfg_builds: usize,
    pub(crate) dt_builds: usize,
    pub(crate) la_builds: usize,
    pub(crate) cfg_ns: u64,
    pub(crate) dt_ns: u64,
    pub(crate) la_ns: u64,
    /// Step-cache hash chain: the previous step's output hash is this
    /// step's input hash, so cache hits never re-hash the function.
    /// `fnh` hashes the FnJob input maps once per function. `pk` is
    /// the function's file key; `stepfile` is its per-step cache file,
    /// loaded lazily and written back once if `stepfile_dirty`.
    pub(crate) clif_hash: Option<[u8; 32]>,
    pub(crate) fnh: Option<[u8; 32]>,
    pub(crate) pk: Option<[u8; 32]>,
    pub(crate) stepfile: Option<Vec<crate::stepcache::StepEntry>>,
    pub(crate) stepfile_dirty: bool,
    /// `shape_of` result OR'd with the `creates` mask of every mutating
    /// step run since the scan — a superset of the current bits, so a
    /// clear bit still certifies absence while a set bit may be stale
    /// (over-admission: harmless). Never rescanned; the whole point is
    /// that gate checks stay O(1) after the first one.
    fshape: Option<u32>,
    /// Alias pairs already carried onto their targets; facts are inputs
    /// and aliases are permanent, so a pair never needs carrying twice.
    carried: FxHashSet<(Value, Value)>,
    /// Position into `dfg.alias_writes()` covered by the last
    /// `carry_aliases` scan — the list is append-only, so equal lengths
    /// mean no new aliases exist and `wm..len` is exactly the backlog.
    alias_wm: usize,
    /// `dfg.alias_epoch` when `compact_aliases` last ran. Chains only
    /// deepen when an alias's target is itself aliased — an epoch bump —
    /// so equal epochs mean every chain is already flat and the
    /// whole-`values()` scan is dead work.
    compact_epoch: u32,
    /// `proots::alias_map_cfg` for the current `ver` — the param-alias
    /// relation every memory pass needs (dse runs three times).
    amap: Option<VMap<Value>>,
    /// `proots::facts_cfg` for the current `ver` — the edge facts that
    /// feed `amap`, `loadfwd`'s `bounds`/`pmroots`, and any other
    /// proots consumer in this version. `amap` derives from it.
    facts: Option<crate::proots::Facts>,
    /// `loadfwd::isolated` (empty-`nocap` variant) for the current `ver`,
    /// paired with the `(noalias.len(), scoped_na.len())` it was computed
    /// against: `carry_aliases` can grow both sets inside a version, and
    /// they never shrink.
    iso: Option<((usize, usize), FxHashSet<crate::loadfwd::Root>)>,
    /// Direct body blocks of loops looprot has already rotated in this
    /// function. The set survives CFG invalidation for the whole pipeline:
    /// entity ids are stable, and without it `looprot2` can cascade down
    /// the body that the first rotation deliberately shared.
    pub(crate) looprot_body: FxHashSet<Block>,
    /// `Uses` index shared between passes within a version — ~10 steps
    /// need one and each used to rebuild it per fn. `Rc` so callers get
    /// the same owned-snapshot semantics as a local `Uses::new` (stale
    /// after the caller's own mutations until refetched). Keyed on
    /// `(ver, num_insts)` — inst count changes on nearly every
    /// structural mutation — and dropped by `clear()` like the rest.
    /// `RefCell` so the accessor can be `&self`.
    uses: std::cell::RefCell<Option<(u64, usize, std::rc::Rc<crate::uses::Uses>)>>,
}

/// One borrow of the three structural analyses (`&self` tuple).
pub struct CfgDtLa<'a> {
    pub cfg: &'a ControlFlowGraph,
    pub dt: &'a DominatorTree,
    pub la: &'a LoopAnalysis,
}

impl Analysis {
    fn clear(&mut self) {
        self.cfg_fp = None;
        self.cfg_dirty = false;
        self.spare_cfg = self.cfg.take().or_else(|| self.spare_cfg.take());
        self.spare_dt = self.dt.take().or_else(|| self.spare_dt.take());
        self.spare_la = self.la.take().or_else(|| self.spare_la.take());
        self.clear_values();
    }

    /// Drop only the value-keyed caches — used when a mutation left the
    /// CFG edge/block structure provably intact (`edge_fp` match).
    fn clear_values(&mut self) {
        self.amap = None;
        self.facts = None;
        self.iso = None;
        self.uses.get_mut().take();
    }

    /// The pipeline advanced the IR version (a step declared `mutates`).
    /// When the cached CFG's edge fingerprint still matches — the step
    /// rewrote only values/args — cfg/dt/la stay valid and only the
    /// value-keyed caches drop. `creates` (the step's `Step::creates`)
    /// is OR'd into `fshape`: the bits are a superset of the current
    /// shape, so a bit the step could have produced stops certifying
    /// absence from here on.
    pub fn bump(&mut self, func: &Function, creates: u32) {
        let _ = func;
        self.ver += 1;
        if let Some(s) = &mut self.fshape {
            *s |= creates;
        }
        if self.cfg.is_some() {
            self.cfg_dirty = true;
            self.clear_values();
        } else {
            self.clear();
        }
    }

    /// A pass mutated the function mid-step; drop everything computed
    /// against the old state. Same granularity as `bump`: a value-only
    /// rewrite keeps cfg/dt/la (deferred — see `cfg_dirty`).
    pub fn invalidate(&mut self, func: &Function) {
        let _ = func;
        if self.cfg.is_some() {
            self.cfg_dirty = true;
            self.clear_values();
        } else {
            self.clear();
        }
    }

    /// Lazily fills the CFG only — `dt`/`la` build in their own
    /// accessors, so a cfg-only consumer doesn't pay for domtree+loops.
    fn materialize(&mut self, func: &Function) {
        if self.cfg_dirty {
            self.cfg_dirty = false;
            // Resolve the deferred edge fingerprint once: a match keeps
            // cfg/dt/la (value-only rewrites), a miss drops them to the
            // spare shells for rebuild below.
            if self.cfg.is_some() && self.cfg_fp != Some(edge_fp(func)) {
                self.cfg_fp = None;
                self.spare_cfg = self.cfg.take().or_else(|| self.spare_cfg.take());
                self.spare_dt = self.dt.take().or_else(|| self.spare_dt.take());
                self.spare_la = self.la.take().or_else(|| self.spare_la.take());
            }
        }
        if self.cfg.is_some() {
            debug_assert_eq!(
                self.cfg_fp,
                Some(edge_fp(func)),
                "analysis read after IR mutation without Analysis::invalidate()"
            );
        } else {
            self.cfg_fp = Some(edge_fp(func));
            let t = std::time::Instant::now();
            let mut cfg = self.spare_cfg.take().unwrap_or_else(ControlFlowGraph::new);
            cfg.compute(func);
            self.cfg = Some(cfg);
            self.cfg_ns += t.elapsed().as_nanos() as u64;
            self.cfg_builds += 1;
        }
    }

    /// Hand the pipeline's cfg/domtree to the Context at pipeline end.
    /// Materialize first — under `cfg_dirty` the cached graph may be
    /// stale and must be checked before it is exported.
    pub fn take_cfg_dt(
        &mut self,
        func: &Function,
    ) -> Option<(ControlFlowGraph, DominatorTree)> {
        self.materialize(func);
        if self.cfg.is_some() && self.dt.is_some() {
            Some((self.cfg.take().unwrap(), self.dt.take().unwrap()))
        } else {
            None
        }
    }

    /// Borrow/move the cached cfg+domtree (or spare allocations if missing)
    /// into a `jumpthread::Cd` epoch box. Return it via `restore_cd`.
    pub fn take_cd(&mut self, func: &Function) -> jumpthread::Cd {
        if self.cfg.is_some() {
            self.materialize(func);
        }
        if let (Some(c), Some(d)) = (self.cfg.take(), self.dt.take()) {
            jumpthread::Cd::from_parts(c, d)
        } else {
            let sc = self.cfg.take().or_else(|| self.spare_cfg.take());
            let sd = self.dt.take().or_else(|| self.spare_dt.take());
            self.cfg_fp = None;
            self.cfg_dirty = false;
            match (sc, sd) {
                (Some(c), Some(d)) => jumpthread::Cd::from_spare(c, d),
                (Some(c), None) => jumpthread::Cd::from_spare(c, DominatorTree::new()),
                (None, Some(d)) => jumpthread::Cd::from_spare(ControlFlowGraph::new(), d),
                (None, None) => jumpthread::Cd::new(),
            }
        }
    }

    /// Return a `jumpthread::Cd` to the cache: a fresh pair repopulates
    /// `cfg`/`dt` (clearing `la` and refreshing `cfg_fp` only if `Cd`
    /// actually recomputed); a stale pair parks its backing storage in
    /// `spare_cfg`/`spare_dt`.
    pub fn restore_cd(&mut self, func: &Function, cd: jumpthread::Cd) {
        let Some((c, d, fresh, rebuilt)) = cd.into_parts() else {
            return;
        };
        if fresh {
            #[cfg(debug_assertions)]
            if cfg!(test) || pliron_cfg::env_is("PLIRON_VERIFY", "full") {
                let check = ControlFlowGraph::with_function(func);
                for b in func.layout.blocks() {
                    let a: Vec<_> = c.pred_iter(b).map(|e| (e.block, e.inst)).collect();
                    let e: Vec<_> = check.pred_iter(b).map(|e| (e.block, e.inst)).collect();
                    debug_assert_eq!(a, e, "cd restored fresh with stale preds for {b}");
                    let sa: Vec<_> = c.succ_iter(b).collect();
                    let se: Vec<_> = check.succ_iter(b).collect();
                    debug_assert_eq!(sa, se, "cd restored fresh with stale succs for {b}");
                }
            }
            if rebuilt || self.cfg_fp.is_none() {
                let fp = edge_fp(func);
                if self.cfg_fp != Some(fp) {
                    self.spare_la = self.la.take().or_else(|| self.spare_la.take());
                    self.cfg_fp = Some(fp);
                }
            }
            self.cfg = Some(c);
            self.dt = Some(d);
            self.cfg_dirty = false;
        } else {
            self.cfg_fp = None;
            self.cfg_dirty = false;
            self.spare_cfg = Some(c);
            self.spare_dt = Some(d);
            self.spare_la = self.la.take().or_else(|| self.spare_la.take());
            self.cfg = None;
            self.dt = None;
        }
    }

    /// Recompute whatever is missing, then borrow all three.
    pub fn cfg_dt_la<'a>(&'a mut self, func: &Function) -> CfgDtLa<'a> {
        self.materialize(func);
        if self.dt.is_none() {
            let t = std::time::Instant::now();
            let mut dt = self.spare_dt.take().unwrap_or_else(DominatorTree::new);
            dt.compute(func, self.cfg.as_ref().unwrap());
            self.dt = Some(dt);
            self.dt_ns += t.elapsed().as_nanos() as u64;
            self.dt_builds += 1;
        }
        if self.la.is_none() {
            let t = std::time::Instant::now();
            let mut la = self.spare_la.take().unwrap_or_else(LoopAnalysis::new);
            la.compute(func, self.cfg.as_ref().unwrap(), self.dt.as_ref().unwrap());
            self.la = Some(la);
            self.la_ns += t.elapsed().as_nanos() as u64;
            self.la_builds += 1;
        }
        CfgDtLa {
            cfg: self.cfg.as_ref().unwrap(),
            dt: self.dt.as_ref().unwrap(),
            la: self.la.as_ref().unwrap(),
        }
    }

    /// The cached domtree under a shared borrow. Caller must have
    /// materialized it first (`cfg_dt`/`cfg_dt_la`); lets `&self`
    /// consumers like `uses()` run while the borrow is held.
    pub fn domtree(&self) -> &DominatorTree {
        self.dt.as_ref().expect("Analysis::domtree before cfg_dt")
    }

    /// Recompute whatever is missing, then borrow cfg+domtree.
    pub fn cfg_dt<'a>(&'a mut self, func: &Function) -> (&'a ControlFlowGraph, &'a DominatorTree) {
        self.materialize(func);
        if self.dt.is_none() {
            let t = std::time::Instant::now();
            let mut dt = self.spare_dt.take().unwrap_or_else(DominatorTree::new);
            dt.compute(func, self.cfg.as_ref().unwrap());
            self.dt = Some(dt);
            self.dt_ns += t.elapsed().as_nanos() as u64;
            self.dt_builds += 1;
        }
        (self.cfg.as_ref().unwrap(), self.dt.as_ref().unwrap())
    }

    pub fn cfg<'a>(&'a mut self, func: &Function) -> &'a ControlFlowGraph {
        self.materialize(func);
        self.cfg.as_ref().unwrap()
    }

    /// The `Uses` index for the current `(ver, num_insts)` — shared so
    /// the steps that want a use map build it once per IR version
    /// instead of once each. The returned `Rc` is an owned snapshot
    /// like a local `Uses::new`: it does not track later mutation —
    /// refetch (or `refresh_uses`) at the points a local map would be
    /// rebuilt.
    // r[impl clif.analysis.uses]
    pub fn uses(&self, func: &Function) -> std::rc::Rc<crate::uses::Uses> {
        let mut slot = self.uses.borrow_mut();
        let shape = func.dfg.num_insts();
        if slot
            .as_ref()
            .is_none_or(|&(v, s, _)| v != self.ver || s != shape)
        {
            *slot = Some((
                self.ver,
                shape,
                std::rc::Rc::new(crate::uses::Uses::new(func)),
            ));
        }
        slot.as_ref().unwrap().2.clone()
    }

    /// Install `u`, built from `func` as it is now, as the shared index
    /// for the current IR state (a step that built one privately while
    /// `cfg_dt` held `self` hands it over for later readers).
    pub fn adopt_uses(&self, func: &Function, u: std::rc::Rc<crate::uses::Uses>) {
        *self.uses.borrow_mut() = Some((self.ver, func.dfg.num_insts(), u));
    }

    /// The shared `Uses` index if one is already built for the current
    /// `(ver, num_insts)`; never builds (for a step that wants the map
    /// only on some paths and must not pay for it on the others).
    pub fn uses_cached(&self, func: &Function) -> Option<std::rc::Rc<crate::uses::Uses>> {
        let slot = self.uses.borrow();
        let shape = func.dfg.num_insts();
        slot.as_ref()
            .filter(|&&(v, s, _)| v == self.ver && s == shape)
            .map(|(_, _, u)| u.clone())
    }

    /// Rebuild `uses` after in-step mutation (the keyed shape may not
    /// have changed for pure value edits).
    pub fn refresh_uses(&self, func: &Function) -> std::rc::Rc<crate::uses::Uses> {
        self.uses.borrow_mut().take();
        self.uses(func)
    }

    /// Everything `dse::run` reads before mutating — `(cfg, param-src
    /// alias map, isolated roots)` — with the alias map and isolation
    /// set cached per `ver` so dse's three pipeline runs compute them at
    /// most once per IR state. The returned durations are the
    /// (possibly cache-hit) `amap`/`iso` build times, reported by
    /// `dseprof` as `ps`/`iso`.
    ///
    /// `iso` keys on `(noalias.len(), scoped_na.len())` in addition to
    /// `ver`: `carry_aliases` can grow both `Pipe` sets inside a version,
    /// and they never shrink.
    pub fn dse_inputs<'a>(
        &'a mut self,
        func: &Function,
        noalias: &FxHashSet<Value>,
        scoped_na: &FxHashSet<Value>,
        cfrozen: &FxHashMap<FuncRef, u64>,
    ) -> (
        &'a ControlFlowGraph,
        &'a VMap<Value>,
        &'a FxHashSet<crate::loadfwd::Root>,
        std::time::Duration,
        std::time::Duration,
    ) {
        // `t_ps`/`t_iso` only feed `dseprof` log lines — skip the clock
        // reads unless `pliron::dse` tracing is live.
        let prof = crate::config::tracing_on()
            && tracing::enabled!(target: "pliron::dse", tracing::Level::INFO);
        let t = prof.then(std::time::Instant::now);
        self.materialize(func);
        if self.facts.is_none() {
            self.facts = Some(crate::proots::facts_cfg(func, self.cfg.as_ref().unwrap()));
        }
        if self.amap.is_none() {
            self.amap = Some(crate::proots::alias_of(self.facts.as_ref().unwrap()));
        }
        let t_ps = t.map_or(std::time::Duration::ZERO, |t| t.elapsed());
        let t = prof.then(std::time::Instant::now);
        if self
            .iso
            .as_ref()
            .is_none_or(|&(n, _)| n != (noalias.len(), scoped_na.len()))
        {
            self.iso = Some((
                (noalias.len(), scoped_na.len()),
                crate::loadfwd::isolated(
                    func,
                    noalias,
                    self.amap.as_ref().unwrap(),
                    cfrozen,
                    scoped_na,
                ),
            ));
        }
        (
            self.cfg.as_ref().unwrap(),
            self.amap.as_ref().unwrap(),
            &self.iso.as_ref().unwrap().1,
            t_ps,
            t.map_or(std::time::Duration::ZERO, |t| t.elapsed()),
        )
    }

    /// `ver` counter — bumping it is how the driver invalidates the
    /// whole cache between steps.
    pub fn version(&self) -> u64 {
        self.ver
    }

    /// `loadfwd`'s entry inputs — `(cfg, edge facts, param-alias map)` —
    /// each computed at most once per `ver` (the facts are shared with
    /// `dse_inputs`' `amap` source). Snapshots: callers treat them like
    /// locals built at this point — stale after their own mutations.
    pub fn lf_inputs<'a>(
        &'a mut self,
        func: &Function,
    ) -> (
        &'a ControlFlowGraph,
        &'a crate::proots::Facts,
        &'a VMap<Value>,
    ) {
        self.materialize(func);
        if self.facts.is_none() {
            self.facts = Some(crate::proots::facts_cfg(func, self.cfg.as_ref().unwrap()));
        }
        if self.amap.is_none() {
            self.amap = Some(crate::proots::alias_of(self.facts.as_ref().unwrap()));
        }
        (
            self.cfg.as_ref().unwrap(),
            self.facts.as_ref().unwrap(),
            self.amap.as_ref().unwrap(),
        )
    }

    /// The function's `shape` bits as a superset: scanned lazily once,
    /// then widened by each mutating step's `creates` (see `bump`).
    /// Callers must treat set bits as "may be present" — only a clear
    /// bit certifies absence.
    pub fn shape_bits(&mut self, func: &Function) -> u32 {
        match self.fshape {
            Some(s) => s,
            None => {
                let s = shape_of(func);
                self.fshape = Some(s);
                s
            }
        }
    }

    /// A mutating step discovered it introduced `mask` shape bits the
    /// function lacked — stamp them into the cached superset. `None` is
    /// left alone: the next `shape_bits` rescans and sees the new shape
    /// anyway. The precise alternative to listing the bit in `creates`,
    /// which `bump` unions in on *every* run (fired or not) — for rare
    /// mints like `shape::I128` that would poison the gate on every
    /// function, not just the ones where the mint path ran.
    pub fn stamp_shape(&mut self, mask: u32) {
        if let Some(s) = &mut self.fshape {
            *s |= mask;
        }
    }
}

// r[impl clif.step]
pub struct Step {
    /// `PLIRON_PIPELINE` name (unique per entry).
    pub name: &'static str,
    /// Counter name consumed by `PLIRON_OPT_BISECT`; `None` for steps
    /// that never drew a bisect unit (keeps numbering stable).
    pub bisect: Option<&'static str>,
    /// `PLIRON_STATS` label, or "" for no per-step stats line.
    pub stat: &'static str,
    /// Run the verifier after this step under `verify_full`.
    pub verify: bool,
    /// The step may rewrite the function — the driver bumps the
    /// analysis version after it runs. Pure steps keep the cache.
    pub mutates: bool,
    /// Worth a per-step disk entry under `PLIRON_STEPCACHE`: the
    /// expensive passes. Cheap steps recompute on a partial miss —
    /// a file read + stencil deserialize costs more than they do.
    pub cached: bool,
    /// `shape` bits the function must have for this step to possibly
    /// apply. Checked per function at run time (not selection time):
    /// earlier steps can create the shape a later step needs.
    pub shape: u32,
    /// `shape` bits of which at least one must be present — for steps
    /// whose sub-transforms need different shapes (e.g. `mergechain`
    /// merges `jump` chains or rewrites `brif` dispatches). Skipped
    /// only when every bit is absent.
    pub any: u32,
    /// `shape` bits this step may introduce where none existed, OR'd
    /// into the cached superset after the step runs (`shape::CREATED`
    /// for ordinary rewrite passes; `creates_all` for steps that
    /// materialize a whole instruction kind — see the const's comment).
    /// Under-declaring only over-skips later gated steps (missed
    /// optimizations), never miscompiles — `PLIRON_SHAPE_CHECK` catches
    /// it on the corpus.
    pub creates: u32,
    /// Coarse `effect::*` domains this step may mutate when it fires.
    /// Defaults to `effect::ALL` (conservative); `PLIRON_EFFECT_CHECK=1`
    /// audits narrower declarations without skipping.
    pub effects: u32,
    pub gate: Gate,
    pub run: fn(&mut Pipe, &mut Analysis) -> usize,
    /// Per-step `pliron::step` callsite, resolved once — `dyn_site`
    /// takes a global mutex per call, which every worker hit per step
    /// per function.
    pub site: std::sync::OnceLock<&'static crate::trace::DynSite>,
    /// Allocation-site index for a counting global allocator
    /// (`pliron_cfg::alloc_site`, clif-check's `PLIRON_ALLOCSTATS`),
    /// registered once per step.
    pub alloc_site: std::sync::OnceLock<u32>,
}

impl Step {
    /// `shape` requirement, builder-style: `step(..).needs(shape::LOOPS)`.
    const fn needs(mut self, mask: u32) -> Step {
        self.shape |= mask;
        self
    }
    /// At-least-one `shape` requirement: `step(..).needs_any(a | b)`.
    const fn needs_any(mut self, mask: u32) -> Step {
        self.any |= mask;
        self
    }
    /// The step may materialize inst kinds the function never had —
    /// every shape bit becomes possibly-present after it mutates. All
    /// but `shape::I128`: minting an *i128-typed* value needs an
    /// explicit wide emission (`iconcat`, `uextend.i128`, …) that the
    /// generic "new inst kind" steps never do — the audit's minters
    /// (`vecslot`, `carrychain`, `loopversion`/`bcheck` wide guards)
    /// stamp it precisely through `note_i128_mint`. Blanket-setting it
    /// would poison the gate on every mutating run.
    const fn creates_all(mut self) -> Step {
        self.creates = u32::MAX & !shape::I128;
        self
    }
    /// Declare the coarse `effect::*` domains this step may mutate.
    const fn effects(mut self, mask: u32) -> Step {
        self.effects = mask;
        self
    }
}

const fn step(
    name: &'static str,
    stat: &'static str,
    gate: Gate,
    run: fn(&mut Pipe, &mut Analysis) -> usize,
) -> Step {
    Step {
        name,
        bisect: Some(name),
        stat,
        verify: true,
        mutates: true,
        cached: false,
        shape: 0,
        any: 0,
        creates: shape::CREATED,
        gate,
        run,
        site: std::sync::OnceLock::new(),
        alloc_site: std::sync::OnceLock::new(),
        effects: effect::ALL,
    }
}

/// `step` for the passes heavy enough that replaying a cached result
/// beats recomputing (`PLIRON_TIMING` shows the top of the list).
const fn cstep(
    name: &'static str,
    stat: &'static str,
    gate: Gate,
    run: fn(&mut Pipe, &mut Analysis) -> usize,
) -> Step {
    Step {
        name,
        bisect: Some(name),
        stat,
        verify: true,
        mutates: true,
        cached: true,
        shape: 0,
        creates: shape::CREATED,
        any: 0,
        gate,
        run,
        site: std::sync::OnceLock::new(),
        alloc_site: std::sync::OnceLock::new(),
        effects: effect::ALL,
    }
}

pub fn run_pipeline(p: &mut Pipe) {
    corpus_dump(p);
    // lcse splits offsets the aarch64 encoder cannot take as an
    // immediate (clifpeep `amode_off_fits`; `PLIRON_BIGOFF=0` disables).
    // Not for wasm, whose host ISA is bookkeeping only.
    clifpeep::set_bigoff(p.target.is_aarch64() && !pliron_cfg::env_is("PLIRON_BIGOFF", "0"));
    // `inst_region` and the scoped-noalias seed are derived from keyed
    // inputs and used only by steps — never keyed themselves, never read
    // post-pipeline — so they seed lazily inside `run_steps` after the
    // cache lookup: a whole-pipeline hit never pays them (they were
    // measurable per-function setup on warm builds, mcprof-pre counters).
    match crate::diffcheck::mode_for(p.fname) {
        None => {
            run_steps(p, false);
        }
        Some(crate::diffcheck::Mode::PerStep) => {
            run_steps(p, true);
        }
        Some(crate::diffcheck::Mode::Whole) => run_whole_checked(p),
    }
    // The pool only serves the passes of one function.
    crate::bufpool::release();
}

/// Block regions for the function as it is *now*: a block's region is the
/// deepest region containing every instruction it holds (by `inst_region`).
/// A block that a CLIF pass merged across a region boundary
/// (an inlined `&self` helper's block fused with the caller's continuation)
/// gets the outer region, so the helper's frozen-operand claim no longer
/// covers the caller's code (uiua `Shape::extend_from_slice`: loadfwd kept
/// a SmallVec capacity across `try_reserve`, 2026-10-22). A side-effecting
/// instruction with no recorded region (created by a pass) leaves its block
/// without one; new pure ones are ignored.
pub fn live_block_region(p: &Pipe) -> FxHashMap<Block, Ptr<BasicBlock>> {
    if p.inst_region.is_empty() {
        // Off (`PLIRON_LIVEREGION=0`) or no regions: the static map.
        return p.block_region.clone();
    }
    live_regions(&p.clctx.func, &p.inst_region, p.region_parent)
}

/// `live_block_region` over explicit inputs (see there).
pub fn live_regions(
    func: &Function,
    inst_region: &FxHashMap<Inst, Ptr<BasicBlock>>,
    rpar: &pliron::cols::ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
) -> FxHashMap<Block, Ptr<BasicBlock>> {
    let mut out = FxHashMap::default();
    // `anc` holds the ancestor chain of `anc_of`, rebuilt only when the
    // running region changes: most instructions of a block share its
    // region, and the chain was a fresh `Vec` per instruction.
    let mut anc: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut anc_of: Option<Ptr<BasicBlock>> = None;
    // The last pair asked and its answer: a block mixing a helper's
    // instructions with its caller's asks the same pair again and again.
    let mut last: Option<(Ptr<BasicBlock>, Ptr<BasicBlock>, Option<Ptr<BasicBlock>>)> = None;
    let mut lca = |a: Ptr<BasicBlock>, b: Ptr<BasicBlock>| -> Option<Ptr<BasicBlock>> {
        if a == b {
            return Some(a);
        }
        if let Some((la, lb, lr)) = last
            && la == a
            && lb == b
        {
            return lr;
        }
        if anc_of != Some(a) {
            anc.clear();
            let mut x = Some(a);
            while let Some(r) = x {
                if anc.len() > 64 {
                    break;
                }
                anc.push(r);
                x = rpar.get(r).copied().filter(|&q| q != r);
            }
            anc_of = Some(a);
        }
        let mut res = None;
        let mut y = Some(b);
        let mut n = 0;
        while let Some(r) = y {
            if anc.contains(&r) {
                res = Some(r);
                break;
            }
            n += 1;
            if n > 64 {
                break;
            }
            y = rpar.get(r).copied().filter(|&q| q != r);
        }
        last = Some((a, b, res));
        res
    };
    'blk: for b in func.layout.blocks() {
        let mut reg: Option<Ptr<BasicBlock>> = None;
        for i in func.layout.block_insts(b) {
            let Some(&r) = inst_region.get(&i) else {
                let op = func.dfg.insts[i].opcode();
                if op.is_call() || op.can_store() || op.other_side_effects() {
                    continue 'blk;
                }
                continue;
            };
            reg = match reg {
                None => Some(r),
                Some(q) => match lca(q, r) {
                    Some(q) => Some(q),
                    None => continue 'blk,
                },
            };
        }
        if let Some(r) = reg {
            out.insert(b, r);
        }
    }
    out
}

/// `PLIRON_CORPUS=<dir>` dumps each function's pre-pipeline CLIF (facts
/// header + text body) as `<dir>/<name>.<n>.clif`, giving `clif-check
/// bench` a real-world corpus so pipeline perf work iterates without
/// rustc in the loop.
fn corpus_dump(p: &mut Pipe) {
    use std::sync::OnceLock;
    static DIR: OnceLock<Option<String>> = OnceLock::new();
    let Some(dir) = DIR
        .get_or_init(|| crate::config::env_get("PLIRON_CORPUS").map(str::to_string))
        .as_deref()
    else {
        return;
    };
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let facts = crate::diffcheck::Facts {
        nonnull: Some(&*p.nonnull),
        noalias: Some(&*p.noalias),
        scoped_na: Some(&*p.scoped_na),
        deref: Some(&*p.deref),
        frozen: Some(&*p.frozen),
        nowrite: Some(p.nowrite),
        self_name: Some(p.fname.to_string()),
        derived: Some(&*p.derived),
        // Rebuilt from the names header on replay.
        memcmp: Default::default(),
        // Rebuilt from the nocap header on replay.
        stub_extent: Default::default(),
        undef: None,
        lifetime_starts: None,
        vfacts: Some(&*p.vfacts),
    };
    // Extra replay facts `diffcheck-facts` can't express: the per-callee
    // nocapture arg positions (a `(Inst, arg)` set on `Pipe`) re-keyed by
    // funcref so they survive the round trip, and the FuncId -> symbol
    // map so replays can report real callee names.
    let f = &p.clctx.func;
    let mut nc: Vec<String> = Vec::new();
    for (&(i, a), &ext) in p.nocap.iter() {
        use cranelift_codegen::ir::instructions::CallInfo;
        let info = f.dfg.insts[i].analyze_call(&f.dfg.value_lists, &f.dfg.exception_tables);
        if let CallInfo::Direct(fr, _) | CallInfo::DirectWithSig(fr, _, _) = info {
            nc.push(format!("fn{}:{a}:{ext}", fr.index()));
        }
    }
    nc.sort();
    nc.dedup();
    let mut names: Vec<String> = Vec::new();
    for fr in f.dfg.ext_funcs.keys() {
        if let cranelift_codegen::ir::ExternalName::User(u) = f.dfg.ext_funcs[fr].name {
            let un = &f.params.user_named_funcs()[u];
            if un.namespace == 0
                && let Some(s) = p.fn_names.get(un.index as usize).filter(|s| !s.is_empty())
            {
                names.push(format!("fn{}:{s}", fr.index()));
            }
        }
    }
    names.sort();
    // `lifetimes` anchors are `Inst`s, which have no textual name — emit
    // the anchor's ordinal in layout order; the reader re-derives it.
    let mut ord = FxHashMap::default();
    let mut k = 0u32;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            ord.insert(i, k);
            k += 1;
        }
    }
    let mut bord = FxHashMap::default();
    for (k, b) in f.layout.blocks().enumerate() {
        bord.insert(b, k as u32);
    }
    let lts: Vec<String> = p
        .lifetimes
        .iter()
        .map(|(slots, a, b, s)| {
            let a = a
                .and_then(|i| ord.get(&i).copied())
                .map(|o| format!("i{o}"))
                .unwrap_or_default();
            let b = bord.get(b).map(|o| format!("b{o}")).unwrap_or_default();
            let ss = slots
                .iter()
                .map(|s| format!("s{}", s.index()))
                .collect::<Vec<_>>()
                .join("+");
            format!("{ss}:{a}:{b}:{}", u8::from(*s))
        })
        .collect();
    // Region-scoped facts (`jumpthread::RegionNN`): regions are pliron
    // blocks, so number them `r<k>` in first-seen order; blocks are layout
    // ordinals like `lifetimes`' anchors.
    let mut rord: FxHashMap<Ptr<BasicBlock>, u32> = FxHashMap::default();
    fn rid(rord: &mut FxHashMap<Ptr<BasicBlock>, u32>, r: Ptr<BasicBlock>) -> u32 {
        let n = rord.len() as u32;
        *rord.entry(r).or_insert(n)
    }
    let mut breg: Vec<String> = Vec::new();
    for b in f.layout.blocks() {
        if let Some(&r) = p.block_region.get(&b) {
            breg.push(format!("b{}=r{}", bord[&b], rid(&mut rord, r)));
        }
    }
    let mut rnn: Vec<(u32, String)> = Vec::new();
    for (&v, rs) in p.region_nn.iter() {
        let rs: Vec<String> = rs.iter().map(|&r| format!("r{}", rid(&mut rord, r))).collect();
        rnn.push((v.as_u32(), format!("v{}:{}", v.as_u32(), rs.join("+"))));
    }
    rnn.sort();
    // Parents of every region seen so far, to the root.
    let mut rpar: Vec<String> = Vec::new();
    let mut todo: Vec<Ptr<BasicBlock>> = rord.keys().copied().collect();
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    while let Some(r) = todo.pop() {
        if !seen.insert(r) {
            continue;
        }
        if let Some(&q) = p.region_parent.get(r) {
            rpar.push(format!("r{}<r{}", rid(&mut rord, r), rid(&mut rord, q)));
            todo.push(q);
        }
    }
    rpar.sort();
    let regions = if breg.is_empty() && rnn.is_empty() {
        String::new()
    } else {
        format!(
            "; diffcheck-bregion: {}\n; diffcheck-rparent: {}\n; diffcheck-rnn: {}\n",
            breg.join(","),
            rpar.join(","),
            rnn.into_iter().map(|(_, s)| s).collect::<Vec<_>>().join(",")
        )
    };
    let syms = p.corpus_syms.map_or(String::new(), |s| s.header());
    let text = format!(
        "{}; diffcheck-nocap: {}\n; diffcheck-names: {}\n; diffcheck-lifetimes: {}\n{regions}{syms}{}",
        crate::diffcheck::facts_header(&p.clctx.func, &facts),
        nc.join(","),
        names.join(","),
        lts.join(","),
        crate::diffcheck::clif_text(&p.clctx.func)
    );
    // `safe_name` keeps 80 chars, and mangled generic names share long
    // prefixes (regex's eleven `ExecNoSync` methods): a truncated name gets
    // its full name's FNV-1a hash so corpus files map back to one symbol.
    let mut name = crate::diffcheck::safe_name(p.fname);
    if p.fname.len() > 80 {
        let h = p.fname.bytes().fold(0x811c9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x01000193));
        name.push_str(&format!("_{h:08x}"));
    }
    let path = std::path::Path::new(dir).join(format!("{name}.{n}.clif"));
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(path, text);
}

/// The steps this run selects, in order: `PLIRON_PIPELINE` if set (plus
/// the `Gate::Always` lowerings), else every default step whose gate
/// holds. Gate decisions are pure functions of `p.flags` + the env
/// snapshot — `p.flags` is fixed for the run — so the list is identical
/// before, during, and after the pipeline. `pipeline_lookup`
/// re-evaluates it: a gate flip that changes *which* steps run must
/// miss even when every recorded env read happens to match. `quiet`
/// suppresses the unknown-name diagnostic for that read-only
/// evaluation.
// r[impl clif.step.pipeline]
pub(crate) fn selected(p: &Pipe, quiet: bool) -> Vec<&'static Step> {
    if let Some(list) = &config().pipeline {
        let mut out = Vec::new();
        for name in list {
            match DEFAULT
                .iter()
                .find(|s| s.name == name.as_str() && !matches!(s.gate, Gate::Always))
            {
                Some(s) => out.push(s),
                None if !quiet => eprintln!("PLIRON_PIPELINE: unknown step `{name}`"),
                None => {}
            }
        }
        out.extend(DEFAULT.iter().filter(|s| matches!(s.gate, Gate::Always)));
        out
    } else {
        gate_sel(p)
    }
}

/// `FnFlags` packed for the `SEL_MEMO` and `stepcache` keys — field order only.
pub(crate) fn flags_key(f: &FnFlags) -> u64 {
    (f.jumpthread as u64)
        | (f.unreach as u64) << 1
        | (f.peep as u64) << 2
        | (f.tailmerge as u64) << 3
        | (f.taildup as u64) << 4
        | (f.tailrec as u64) << 5
        | (f.loadfwd as u64) << 6
        | (f.slot_dse as u64) << 7
        | (f.dse as u64) << 8
        | (f.indvars as u64) << 9
        | (f.licm as u64) << 10
        | (f.loopidiom as u64) << 11
        | (f.loopvec as u64) << 12
        | (f.bcheck as u64) << 13
        | (f.slp as u64) << 14
        | (f.keep_dbg_slots as u64) << 15
}

// r[impl clif.step.select]
fn gate_sel(p: &Pipe) -> Vec<&'static Step> {
    thread_local! {
        /// Env gates are process-fixed, so a flags key decides the same
        /// selection every call. Skipped while a stepcache read window
        /// is open — the window must see the gate vars actually consulted.
        static SEL_MEMO: std::cell::RefCell<FxHashMap<u64, Vec<&'static Step>>> =
            Default::default();
    }
    if !pliron_cfg::reads_open() {
        return SEL_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            m.entry(flags_key(&p.flags))
                .or_insert_with(|| DEFAULT.iter().filter(|s| s.gate.ok(p)).collect())
                .clone()
        });
    }
    DEFAULT.iter().filter(|s| s.gate.ok(p)).collect()
}

/// `PLIRON_LT_PROBE=1` (or `=<symbol substring>`): after pipeline entry
/// and every step, print `ltprobe <fn> <step> <anchor gone> <lost>
/// <markers> <lost end markers>` — lifetime markers whose anchor inst left the layout, and of
/// those the ones whose block did too (unresolvable for slotmerge). Diff
/// consecutive lines of one function to see which steps drop markers.
fn lt_probe(p: &Pipe, step: &str) {
    static ON: pliron_cfg::EnvMemo<Option<&'static str>> = pliron_cfg::EnvMemo::new(|| crate::env_get("PLIRON_LT_PROBE"));
    let Some(sel) = *ON else { return };
    if sel != "1" && !p.fname.contains(sel) {
        return;
    }
    let f = &p.clctx.func;
    let (mut gone, mut lost, mut lost_end, mut lost_end_top) = (0, 0, 0, 0);
    for (_, anc, blk, start) in p.lifetimes.iter() {
        if !anc.is_some_and(|i| f.layout.inst_block(i).is_some()) {
            gone += 1;
            if !f.layout.is_block_inserted(*blk) {
                lost += 1;
                lost_end += usize::from(!*start);
                lost_end_top += usize::from(!*start && anc.is_none());
            }
        }
    }
    let ends = p.lifetimes.iter().filter(|l| !l.3).count();
    let ends_top = p.lifetimes.iter().filter(|l| !l.3 && l.1.is_none()).count();
    let ek_gone = p.edge_kills.iter().filter(|e| f.layout.inst_block(e.1).is_none()).count();
    eprintln!(
        "ltprobe {} {step} {gone} {lost} {} {lost_end} {lost_end_top} {ends} {ends_top} {ek_gone}/{}",
        p.fname,
        p.lifetimes.len(),
        p.edge_kills.len()
    );
}

/// Runs the selected steps. With `check_each`, every step that changes
/// the function is differentially checked against its input; returns
/// whether any check reported a mismatch. The step-cache only engages
/// on the normal path — a checked run must see the pipeline actually
/// execute.
fn run_steps(p: &mut Pipe, check_each: bool) -> bool {
    if env_is("PLIRON_SLOTMERGE_MARK", "1") && env_is("PLIRON_SM_MARKFLOW", "1") && !env_is("PLIRON_SM_EDGEKILL", "0") {
        let t0 = hk_t0();
        p.edge_kills = slotmerge::entry_kills(&p.clctx.func, p.lifetimes);
        hk_add(&HK_ENTRYKILLS, t0);
        // Every slot dies as `_Unwind_Resume` takes the unwind out of this
        // frame: MIR emits no StorageDead on cleanup paths, so without this
        // every slot that can unwind stays live into the shared resume
        // tail, and they all overlap there.
        let f = &p.clctx.func;
        for b in f.layout.blocks() {
            for i in f.layout.block_insts(b) {
                use cranelift_codegen::ir::instructions::CallInfo;
                let (CallInfo::Direct(fr, _) | CallInfo::DirectWithSig(fr, _, _)) =
                    f.dfg.insts[i].analyze_call(&f.dfg.value_lists, &f.dfg.exception_tables)
                else {
                    continue;
                };
                if let cranelift_codegen::ir::ExternalName::User(u) = f.dfg.ext_funcs[fr].name {
                    let un = &f.params.user_named_funcs()[u];
                    if un.namespace == 0
                        && p.fn_names.get(un.index as usize).is_some_and(|s| s == "_Unwind_Resume")
                    {
                        p.edge_kills.push((StackSlot::from_u32(u32::MAX - 1), i, slotmerge::KILL_ALL));
                    }
                }
            }
        }
        if env_is("PLIRON_SM_INFO", "all")
            && crate::env_get("PLIRON_SM_INFO_FN").is_none_or(|f| p.fname.contains(f))
        {
            let ends = p.lifetimes.iter().filter(|l| !l.3).count();
            eprintln!("sm-info: entry kills {} for {ends} end markers in {}", p.edge_kills.len(), p.fname);
            for &(s, t, k) in &p.edge_kills {
                let b = p.clctx.func.layout.inst_block(t);
                eprintln!("sm-info:   edge kill {s} on {t} (in {b:?}) dest {k}");
            }
            let f = &p.clctx.func;
            for fr in f.dfg.ext_funcs.keys() {
                if let cranelift_codegen::ir::ExternalName::User(u) = f.dfg.ext_funcs[fr].name {
                    let un = &f.params.user_named_funcs()[u];
                    let name = p.fn_names.get(un.index as usize).map_or("?", |s| s.as_str());
                    eprintln!("sm-info:   {fr} = {name}");
                }
            }
        }
    }
    lt_probe(p, "start");
    let mut an = Analysis::default();
    // `-Cdebuginfo=2` value labels name this CGU's variable pieces: the
    // pipe tier takes such a function only with its labels by rank
    // (`PLIRON_PIPECACHE_LABRANK`, `stepcache::lab_table`), else skips it.
    let pk = if check_each || !crate::stepcache::pipe_tier(p.unopt) {
        None
    } else {
        match crate::stepcache::pipeline_lookup(p, &mut an) {
            crate::stepcache::PipeLookup::Hit => {
                if crate::config::env_is("PLIRON_MCPROF", "1") {
                    crate::stepcache::mcprof_line();
                }
                return false;
            }
            crate::stepcache::PipeLookup::Miss(c) => Some(c),
            crate::stepcache::PipeLookup::Off => None,
        }
    };
    // The outer read window accumulates the union of every step's env
    // reads (frames nest) — but a read set is only meaningful for the
    // disk tier, where a variant must re-validate its env reads in a
    // later process. The in-process tier shares one fixed `config()`,
    // so validation there is vacuous and the recorder stays off:
    // without this, arming a producer for its whole pipeline run
    // turned every `config()` read on that thread into map inserts
    // (~1.5M/compile) and bypassed all the env-value memoizations.
    // `pk` is only `Some` when some tier is on — off means zero
    // recorder overhead for the normal path.
    // Deferred pre-step setup — runs on misses and uncached runs only.
    // `inst_region` is derivable from `block_region` (keyed) + the
    // function (keyed); the scoped seed is derivable from keyed inputs
    // and consumed only by loadfwd. Neither is part of the lookup key,
    // so seeding them here changes no key content.
    if !p.block_region.is_empty() && crate::pass_enabled("PLIRON_LIVEREGION") {
        let t0 = hk_t0();
        let func = &p.clctx.func;
        let mut m = FxHashMap::default();
        for b in func.layout.blocks() {
            if let Some(&r) = p.block_region.get(&b) {
                for i in func.layout.block_insts(b) {
                    m.insert(i, r);
                }
            }
        }
        p.inst_region = m;
        hk_add(&HK_INSTREGION, t0);
    }
    // `PLIRON_SCOPED_NOALIAS=1`: the inlined callees' `noalias` params and
    // their regions as lowered, for loadfwd (`loadfwd::ScopedNa`). Taken
    // here because later `scoped_na` members are carried facts, not params.
    let _scoped = loadfwd::scoped_enabled().then(|| {
        let t0 = hk_t0();
        let r = loadfwd::scoped_enter(loadfwd::scoped_seed(&p.clctx.func, p.noalias, p.scoped_na, p.block_region));
        hk_add(&HK_SCOPED, t0);
        r
    });
    let stats0 = pk.is_some().then(|| p.stats.clone());
    let armed = pk.is_some() && crate::stepcache::enabled() && reads_begin();
    if armed {
        // The bisect budget changes which steps run but is read through
        // a process-global `LazyLock` — it lands in this window only on
        // the first function of a process. Record it explicitly so a
        // pipe variant made under one budget can never hit under another.
        let _ = config().get("PLIRON_OPT_BISECT");
        crate::stepcache::record_vendor_knobs();
    }
    let draws0 = bisect_count();
    let sel = selected(p, false);
    // Per-step wall time accumulates into a dense slot during the loop
    // and merges into `stats.timing` once — a `FxHashMap<&str>` probe
    // per step per function was a measurable leaf.
    let mut step_t = vec![std::time::Duration::ZERO; sel.len()];
    let mut found = false;
    for (i, &s) in sel.iter().enumerate() {
        if !check_each {
            run_step(p, s, &mut an, &mut step_t[i]);
            continue;
        }
        let before = p.clctx.func.clone();
        let before_text = before.display().to_string();
        run_step(p, s, &mut an, &mut step_t[i]);
        if p.clctx.func.display().to_string() != before_text {
            // wasm32: i32 pointers in the sandbox.
            crate::diffcheck::set_ptr32(p.target.ptr_bits == 32);
            found |= crate::diffcheck::check_and_report(
                p.fname,
                s.name,
                &before,
                &p.clctx.func,
                &facts_of(p),
            );
        }
    }
    for (&s, d) in sel.iter().zip(step_t) {
        *p.stats.timing.entry(s.name).or_default() += d;
    }
    let reads = crate::config::reads_take_set();
    let draws = bisect_count() - draws0;
    // `armed` only decides whether `reads` is a real read set (disk
    // tier) or empty (mem tier, where in-process validation is
    // vacuous) — the claim is published either way.
    if let Some(mut claim) = pk {
        let ran = sel.iter().map(|s| s.name);
        crate::stepcache::pipeline_store(&mut claim, p, stats0.as_ref().unwrap(), reads, draws, ran);
    }
    crate::stepcache::flush(&mut an);
    p.stats.cfg_builds += an.cfg_builds;
    p.stats.dt_builds += an.dt_builds;
    p.stats.cfg_ns += an.cfg_ns;
    p.stats.dt_ns += an.dt_ns;
    p.stats.la_ns += an.la_ns;
    p.stats.la_builds += an.la_builds;
    // Hand the pipeline's cfg/domtree to the Context — still exact for
    // the final IR state (`take_cfg_dt` resolves the deferred edge
    // fingerprint first), so `optimize()` skips its per-fn rebuild.
    if let Some((c, d)) = an.take_cfg_dt(&p.clctx.func) {
        p.clctx.cfg = c;
        p.clctx.domtree = d;
        tracing::debug!(target: "pliron::pipeline", "seeded cfg+dt for {}", p.fname);
    }
    found
}

fn facts_of<'a>(p: &'a Pipe) -> crate::diffcheck::Facts<'a> {
    crate::diffcheck::Facts {
        nonnull: Some(p.nonnull),
        noalias: Some(p.noalias),
        scoped_na: Some(p.scoped_na),
        deref: Some(p.deref),
        frozen: Some(p.frozen),
        nowrite: Some(p.nowrite),
        // `cranelift_module` names a declared function `u0:<FuncId>`.
        self_name: Some(format!("u0:{}", p.func_id.as_u32())),
        derived: Some(&*p.derived),
        memcmp: memcmp_refs(&p.clctx.func, p.fn_names),
        stub_extent: crate::diffcheck::stub_extents(&p.clctx.func, |i, k| p.nocap.get(&(i, k)).copied()),
        undef: None,
        lifetime_starts: None,
        vfacts: Some(&*p.vfacts),
    }
}

/// Callees that are libc's `memcmp`/`bcmp` by the module's symbol table.
fn memcmp_refs(f: &Function, fn_names: &[String]) -> FxHashSet<FuncRef> {
    f.dfg
        .ext_funcs
        .keys()
        .filter(|&fr| match f.dfg.ext_funcs[fr].name {
            cranelift_codegen::ir::ExternalName::User(u) => {
                let un = &f.params.user_named_funcs()[u];
                un.namespace == 0
                    && fn_names.get(un.index as usize).is_some_and(|s| s == "memcmp" || s == "bcmp")
            }
            _ => false,
        })
        .collect()
}

/// `PLIRON_DIFFCHECK=1`: check the whole pipeline once per function, and
/// only on a mismatch replay it step by step to name the guilty step.
// r[impl verify.diffcheck.modes]
fn run_whole_checked(p: &mut Pipe) {
    let initial = p.clctx.func.clone();
    let derived0 = p.derived.clone();
    run_steps(p, false);
    let facts = facts_of(p);
    crate::diffcheck::set_ptr32(p.target.ptr_bits == 32);
    let m = match crate::diffcheck::check(
        &initial,
        &p.clctx.func,
        &facts,
        &crate::diffcheck::config_from_env(),
    ) {
        Ok(sum) => {
            if crate::config::tracing_on()
                && tracing::enabled!(target: "pliron::diffcheck", tracing::Level::INFO)
            {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::diffcheck", "diffcheck {} compared={} inconclusive={} {}",
                        p.fname,
                        sum.compared,
                        sum.inconclusive,
                        sum.why.unwrap_or_default().lines().next().unwrap_or("")
                    )
                };
            }
            return;
        }
        Err(m) => m,
    };
    // Replay from the start with per-step checks, then put the real
    // result back so the build carries on exactly as without checking.
    let final_func = std::mem::replace(&mut p.clctx.func, initial.clone());
    let final_derived = std::mem::replace(p.derived, derived0);
    let real_stats = std::mem::take(p.stats);
    p.seed_derived_bits();
    let localized = run_steps(p, true);
    *p.stats = real_stats;
    p.clctx.func = final_func;
    *p.derived = final_derived;
    p.seed_derived_bits();
    if !localized {
        crate::diffcheck::report(
            p.fname,
            "<whole pipeline>",
            &initial,
            &p.clctx.func,
            &facts_of(p),
            &m,
        );
    }
}

/// Names of the steps this run selects, in order (for `clif-check`).
pub fn selected_names(p: &Pipe) -> Vec<&'static str> {
    selected(p, true).iter().map(|s| s.name).collect()
}

/// Runs one step by name regardless of its gate (for `clif-check`).
pub fn run_named(p: &mut Pipe, name: &str) -> Option<usize> {
    let s = DEFAULT.iter().find(|s| s.name == name)?;
    let asite = *s
        .alloc_site
        .get_or_init(|| pliron_cfg::alloc_site_register(s.name));
    let aprev = pliron_cfg::alloc_site_set(asite);
    let k = (s.run)(p, &mut Analysis::default());
    pliron_cfg::alloc_site_set(aprev);
    if p.verify_full
        && let Some((a, b)) = shared_block_call(&p.clctx.func)
    {
        panic!("{} left {a} and {b} sharing one branch argument list in `{}`", s.name, p.fname);
    }
    Some(k)
}

/// Max alias-chain depth and total hop count across the value table.
/// `resolve_aliases` walks chains without compression, so a deep chain
/// arriving at a pass turns its per-inst resolves quadratic; this is the
/// batch diagnostic for that (`PLIRON_CHAIN_PROF`). Memoized suffix
/// lengths keep the scan linear.
fn chain_stats(func: &Function) -> (usize, u64) {
    let mut memo: FxHashMap<Value, u32> = FxHashMap::default();
    let mut path: Vec<Value> = Vec::new();
    let (mut maxd, mut total) = (0usize, 0u64);
    for v in func.dfg.values() {
        path.clear();
        let mut w = v;
        let base = loop {
            if let Some(&md) = memo.get(&w) {
                break md;
            }
            if !func.dfg.value_is_valid(w) {
                break 0;
            }
            match func.dfg.value_alias_dest_for_serialization(w) {
                Some(o) => {
                    path.push(w);
                    w = o;
                }
                None => break 0,
            }
        };
        for (i, &x) in path.iter().enumerate() {
            memo.insert(x, base + (path.len() - i) as u32);
        }
        let d = base + path.len() as u32;
        total += d as u64;
        maxd = maxd.max(d as usize);
    }
    (maxd, total)
}

/// Instruction count at which optimization steps stop paying for
/// themselves (see `run_step`). `PLIRON_GIANT_MAX=<n>` overrides;
/// `=0` disables the bail entirely.
fn giant_max() -> usize {
    static MAX: pliron_cfg::EnvMemo<usize> = pliron_cfg::EnvMemo::new(giant_max_env);
    *MAX
}

fn giant_max_env() -> usize {
    match config()
        .get("PLIRON_GIANT_MAX")
        .and_then(|v| v.parse().ok())
        .unwrap_or(GIANT_MAX)
    {
        0 => usize::MAX,
        n => n,
    }
}
const GIANT_MAX: usize = 50_000;

/// `PLIRON_GIANT_STEPS=a,b,c` — experimental allowlist: steps named in
/// the list still run on over-`giant_max` functions. Lets A/B runs
/// isolate which steps carry giant-function quality.
fn giant_steps() -> Vec<String> {
    if pliron_cfg::reads_open() {
        return giant_steps_env();
    }
    static L: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(giant_steps_env);
    L.clone()
}

fn giant_steps_env() -> Vec<String> {
    config()
        .get("PLIRON_GIANT_STEPS")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

// r[impl clif.step.giant]
// r[impl clif.step.shape]
/// `PLIRON_STEP_FNS=<step>=<lo>..<hi>`: run step `<step>` only in the
/// functions whose `fn_hash` is in `[lo, hi)` (decimal or `0x` hex), and
/// everywhere else as usual. `PLIRON_OPT_FNS` selects functions for the
/// whole optimizer and `PLIRON_OPT_BISECT` needs the serial paths; this
/// halves one step's function set per probe with the build left
/// parallel, which is what the looprot hunt in loro-internal needed
/// (33,000 functions, one step). `PLIRON_STEP_FNS_LOG=<file>` appends
/// `<hash> <name>` for every function the step was allowed in.
fn step_fn_allowed(step: &str, fname: &str) -> bool {
    static SEL: pliron_cfg::EnvMemo<Option<(String, u32, u64)>> = pliron_cfg::EnvMemo::new(|| {
        let v = crate::env_get("PLIRON_STEP_FNS")?;
        let (step, range) = v.split_once('=')?;
        let (lo, hi) = range.split_once("..")?;
        let num = |x: &str| match x.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => x.parse::<u64>().ok(),
        };
        Some((step.to_string(), num(lo)? as u32, num(hi)?))
    });
    let Some((st, lo, hi)) = SEL.as_ref() else {
        return true;
    };
    if st != step {
        return true;
    }
    let h = pliron_cfg::fn_hash(fname);
    let ok = h >= *lo && u64::from(h) < *hi;
    if ok && let Some(f) = crate::env_get("PLIRON_STEP_FNS_LOG") {
        use std::io::Write;
        if let Ok(mut o) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(o, "{h:#010x} {fname}");
        }
    }
    ok
}

fn run_step(p: &mut Pipe, s: &Step, an: &mut Analysis, slot: &mut std::time::Duration) {
    if !step_fn_allowed(s.name, p.fname) {
        return;
    }
    if let Some(b) = s.bisect
        && !crate::config::bisect_in(b, p.fname)
    {
        return;
    }
    // Giant-function bail: generated matchers (Cranelift's ISLE
    // `constructor_simplify`) and pathologically unrolled bodies reach
    // 10⁵+ instructions, where the optimization steps are pure cost —
    // a single superlinear pass burns minutes for wins that are
    // marginal at that scale. Past `PLIRON_GIANT_MAX` instructions
    // only `Gate::Always` correctness lowerings still run; a skipped
    // step can only leave the function unoptimized, never wrong.
    // Checked per step rather than once at selection: a step can grow
    // the function past the limit mid-pipeline (unroll).
    if !matches!(s.gate, Gate::Always)
        && ((p.unopt && !(s.name == "slotmerge" && env_is("PLIRON_SM_POISON", "1")))
            || (p.clctx.func.dfg.num_insts() > giant_max()
                && !((s.name == "slotmerge" || s.name == "deadslot")
                    && !env_is("PLIRON_GIANT_SLOTMERGE", "0"))
                && !giant_steps().iter().any(|n| n == s.name)))
    {
        return;
    }
    // `PLIRON_CHECK_REDUCIBLE=1`: name the step that first makes a
    // function's CFG irreducible (waffle's backend duplicates blocks for
    // those — docs/history/2026-10-27-wasm-size.md). Diagnostic only.
    static CHECK_RED: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| crate::config::env_set("PLIRON_CHECK_REDUCIBLE"));
    let check_red = *CHECK_RED;
    let red_before = check_red && !crate::taildup::irreducible(&p.clctx.func);
    // `PLIRON_TRACE=pliron::step` prints `time.busy` per step×function on
    // span close; the step's real name is the span name (see trace.rs).
    let _s = crate::config::tracing_on().then(|| {
        s.site
            .get_or_init(|| crate::trace::dyn_site("pliron::step", &["fn"], s.name))
            .span_with("fn", p.fname)
            .entered()
    });
    let _pg = p.prof_hook.map(|h| h(s.name));
    let cpu0 = pliron_cfg::step_cpu_timing_on()
        .then(pliron_cfg::thread_cpu_time)
        .flatten();
    let t0 = (cpu0.is_none() && pliron_cfg::step_timing_on()).then(std::time::Instant::now);
    // A step whose required shape bits are absent cannot apply — skip it
    // before any cache lookup. Evaluated on the current state rather than
    // at selection time: earlier steps can create a later step's shape
    // (unrolled bodies seed `slp` pairs, rotations create back edges).
    // `PLIRON_NOSHAPE` disables the skip for A/B debugging;
    // `PLIRON_SHAPE_ONLY=<hex>` masks which bits gate (bisecting).
    // These debug knobs are process-fixed; `EnvMemo` records them in
    // each stepcache read window.
    static SHAPE_ONLY: pliron_cfg::EnvMemo<u32> = pliron_cfg::EnvMemo::new(|| {
        config()
            .get("PLIRON_SHAPE_ONLY")
            .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            .unwrap_or(u32::MAX)
    });
    static NOSHAPE: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| env_set("PLIRON_NOSHAPE"));
    let (mask, noshape) = (*SHAPE_ONLY, *NOSHAPE);
    let req = s.shape & mask;
    let req_any = s.any & mask;
    // Only gated steps pay for the bits — `shape_bits` is version-cached,
    // but the probe itself isn't free either.
    let sbits = if req != 0 || req_any != 0 {
        an.shape_bits(&p.clctx.func)
    } else {
        0
    };
    if !noshape && ((req != 0 && sbits & req != req) || (req_any != 0 && sbits & req_any == 0)) {
        if crate::config::tracing_on()
            && tracing::enabled!(target: "pliron::pipeline", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::pipeline", "shape skip: {} lacks {req:04x} on {}", s.name, p.fname)
            };
        }
        // `PLIRON_SHAPE_CHECK`: run the step anyway and report if it
        // changed the function — the bits are supposed to be necessary
        // conditions, so any mutation means the gate is wrong. The
        // function is restored so the pipeline keeps gated semantics.
        static SHAPE_CHECK: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| env_set("PLIRON_SHAPE_CHECK"));
        let shape_check = *SHAPE_CHECK;
        if shape_check {
            let before = p.clctx.func.clone();
            let before_text = before.display().to_string();
            let derived0 = p.derived.clone();
            let asite = *s
                .alloc_site
                .get_or_init(|| pliron_cfg::alloc_site_register(s.name));
            let aprev = pliron_cfg::alloc_site_set(asite);
            let k = (s.run)(p, an);
            pliron_cfg::alloc_site_set(aprev);
            if k > 0 || p.clctx.func.display().to_string() != before_text {
                eprintln!("SHAPE-GATE VIOLATION: {} fired on {}", s.name, p.fname);
            }
            p.clctx.func = before;
            *p.derived = derived0;
            p.seed_derived_bits();
            an.invalidate(&p.clctx.func);
        }
        if let Some(c0) = cpu0 {
            if let Some(c1) = pliron_cfg::thread_cpu_time() {
                *slot += c1.saturating_sub(c0);
            }
        } else if let Some(t0) = t0 {
            *slot += t0.elapsed();
        }
        return;
    }
    p.cur_step = s.name;
    let prof_chain = crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::pipeline", tracing::Level::INFO);
    if prof_chain {
        let (m, t) = chain_stats(&p.clctx.func);
        if m >= 8 {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::pipeline", "chain {m} (tot {t}) entering {} on {}", s.name, p.fname)
            };
        }
    }
    // `PLIRON_PROF_COVERAGE=1` (with a profile): blocks in the layout that
    // have no count, before and after the step; the difference is what
    // the step created without handing a count on.
    static COVER: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| env_set("PLIRON_PROF_COVERAGE"));
    let uncounted = |p: &Pipe| -> usize {
        p.clctx.func.layout.blocks().filter(|b| !p.prof.contains_key(b)).count()
    };
    let cover0 = (*COVER && !p.prof.is_empty()).then(|| uncounted(p));
    let size0 = (cpu0.is_some() || t0.is_some()).then(|| {
        let f = &p.clctx.func;
        (f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks(), f.layout.blocks().count())
    });
    // Bucket the step's allocations under its site index so a counting
    // allocator (clif-check `PLIRON_ALLOCSTATS`) can rank alloc churn.
    let asite = *s
        .alloc_site
        .get_or_init(|| pliron_cfg::alloc_site_register(s.name));
    let aprev = pliron_cfg::alloc_site_set(asite);
    let lf3_gate = {
        static G: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADFWD3_GATE", "1"));
        *G
    };
    let repeat_gate = {
        static G: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_REPEAT_GATE", "1"));
        *G
    };
    let effect_check = {
        static G: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_EFFECT_CHECK", "1"));
        *G
    };
    let effect_gate = {
        static G: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_EFFECT_GATE", "1"));
        *G
    };
    let track_eff = effect_check || effect_gate;
    if repeat_gate {
        match s.name {
            "licm2" if an.licm_idle.take() == Some(an.change_ver) => {
                // `licm` was already idle at this exact `change_ver`, so
                // `licm2` is guaranteed idle too; preserve that for `licm3`.
                an.licm2_idle = Some(an.change_ver);
                return;
            }
            "webmerge2" if an.webmerge_idle.take() == Some(an.change_ver) => return,
            "memcmpk2" if an.memcmpk_idle.take() == Some(an.change_ver) => return,
            _ => {}
        }
    }
    let sz0 = (s.mutates
        && (s.name == "licm2"
            || ((lf3_gate || track_eff) && s.name == "loadfwd2")
            || (repeat_gate && matches!(s.name, "licm" | "webmerge" | "memcmpk"))
            || an.licm2_idle.is_some()
            || an.lf2_idle.is_some()
            || (an.dirty_lf2.is_some() && s.effects & effect::LF_RELEVANT != 0)
            || an.licm_idle.is_some()
            || an.webmerge_idle.is_some()
            || an.memcmpk_idle.is_some()))
    .then(|| {
        let f = &p.clctx.func;
        (f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks())
    });
    an.last_effects = None;
    let k = if s.cached && p.clctx.func.dfg.values_labels.is_none() {
        match crate::stepcache::lookup(p, s, an) {
            Some(k) => k,
            None => crate::stepcache::compute(p, s, an),
        }
    } else {
        let k = (s.run)(p, an);
        if s.mutates {
            // The next cached step's chain key must see this mutation.
            an.clif_hash = None;
        }
        k
    };
    let eff_override = an.last_effects.take();
    pliron_cfg::alloc_site_set(aprev);
    if let Some(s0) = sz0 {
        let f = &p.clctx.func;
        let s1 = (f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks());
        let fired = eff_override.map_or(k > 0, |e| e != 0) || s1 != s0;
        let step_eff = eff_override.unwrap_or(s.effects);
        if fired {
            an.change_ver += 1;
            if s.name != "licm2" {
                an.licm2_idle = None;
            }
            if s.name != "loadfwd2" {
                an.lf2_idle = None;
                if let Some(d) = &mut an.dirty_lf2 {
                    *d |= step_eff;
                    if *d & effect::LF_RELEVANT != 0 {
                        if crate::config::tracing_on()
                            && tracing::enabled!(target: "pliron::effect", tracing::Level::INFO)
                            && pliron_cfg::tracing_on()
                        {
                            tracing::info!(
                                target: "pliron::effect",
                                "lf2-block {} {:#x} {}",
                                s.name,
                                step_eff,
                                p.fname
                            );
                        }
                        // Drop immediately so later steps stop paying for
                        // `sz0` snapshots once `loadfwd3` can no longer skip.
                        an.dirty_lf2 = None;
                        if effect_check {
                            an.dirty_lf2_steps.clear();
                        }
                    } else if effect_check {
                        an.dirty_lf2_steps.push(s.name);
                    }
                }
            }
            if s.name != "licm" {
                an.licm_idle = None;
            }
            if s.name != "webmerge" {
                an.webmerge_idle = None;
            }
            if s.name != "memcmpk" {
                an.memcmpk_idle = None;
            }
        }
        if s.name == "licm2" {
            an.licm2_idle = (!fired).then_some(an.change_ver);
        }
        if s.name == "loadfwd2" {
            if lf3_gate {
                an.lf2_idle = (!fired).then_some(an.change_ver);
            }
            if track_eff {
                an.dirty_lf2 = (!fired).then_some(0);
                if effect_check {
                    an.dirty_lf2_steps.clear();
                }
            }
        }
        if repeat_gate {
            match s.name {
                "licm" => an.licm_idle = (!fired).then_some(an.change_ver),
                "webmerge" => an.webmerge_idle = (!fired).then_some(an.change_ver),
                "memcmpk" => an.memcmpk_idle = (!fired).then_some(an.change_ver),
                _ => {}
            }
        }
    }
    if s.name == "slotmerge" && k > 0 {
        p.slots_merged = true;
    }
    let dt = if let Some(c0) = cpu0 {
        pliron_cfg::thread_cpu_time().map(|c1| c1.saturating_sub(c0))
    } else {
        t0.map(|t0| t0.elapsed())
    };
    if let Some(d) = dt {
        *slot += d;
        trace(s.name, d.as_secs_f64() * 1e3, p.fname);
        // Some steps report 0 after removing blocks: count a size change
        // as an effect too.
        let f = &p.clctx.func;
        let fired = eff_override.map_or(k > 0, |e| e != 0)
            || size0 != Some((f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks(), f.layout.blocks().count()));
        let e = p.stats.effect.entry(s.name).or_default();
        e.0 += 1;
        if fired {
            e.1 += 1;
        } else {
            e.2 += d;
        }
        let fam = s.name.trim_end_matches(|c: char| c.is_ascii_digit());
        if an.idle_at.get(fam) == Some(&an.eff_ver) {
            let e = p.stats.repeat.entry(s.name).or_default();
            e.0 += 1;
            e.1 += fired as u32;
            e.2 += d;
        }
        if fired {
            an.eff_ver += 1;
        } else {
            an.idle_at.insert(fam, an.eff_ver);
        }
    }
    if let Some(c0) = cover0 {
        let c1 = uncounted(p);
        if c1 > c0 {
            eprintln!("profcover: {} +{}", s.name, c1 - c0);
        }
    }
    lt_probe(p, s.name);
    // `PLIRON_CLIF_STEPS=1` (with `PLIRON_CLIF`): dump after every step that
    // reports a change, including the steps that don't dump themselves.
    if k > 0 && p.dump && *CLIF_STEPS {
        p.dump(&format!("{} [step]", s.name));
    }
    if s.mutates {
        // Not conditional on `k`: a pass that removes blocks but
        // reports 0 would leave cfg/domtree stale for the next step.
        // `bump` fingerprints the CFG: a value-only step keeps the
        // cached cfg/dt/la and drops just the value-keyed caches.
        an.bump(&p.clctx.func, s.creates);
        if prof_chain {
            let (m, t) = chain_stats(&p.clctx.func);
            if m >= 8 {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::pipeline", "chain {m} (tot {t}) made by {} on {}", s.name, p.fname)
                };
            }
        }
        if k > 0 {
            p.since_reap = true;
            // Alias targets can themselves be aliased later, so chains
            // grow a hop per re-alias — flatten before the next step's
            // per-inst resolves multiply by the depth. Every alias write
            // bumps `alias_epoch`, so no bump since the last compaction
            // means nothing can be deeper than a hop.
            // r[impl clif.alias]
            if p.clctx.func.dfg.alias_epoch() != an.compact_epoch {
                p.clctx.func.dfg.compact_aliases();
                an.compact_epoch = p.clctx.func.dfg.alias_epoch();
            }
            carry_aliases(p, an);
        }
    }
    carry_renames(p);
    p.log(if s.stat.is_empty() { s.name } else { s.stat }, k);
    if red_before && crate::taildup::irreducible(&p.clctx.func) {
        eprintln!("pliron: {} made `{}` irreducible", s.name, p.fname);
    }
    if s.verify
        && p.verify_full
        && let Err(e) = cranelift_codegen::verify_function(&p.clctx.func, p.isa.flags())
    {
        panic!(
            "{} broke `{}`: {e}\n{}",
            s.name,
            p.fname,
            p.clctx.func.display()
        );
    }
    if p.verify_full
        && let Some((a, b)) = shared_block_call(&p.clctx.func)
    {
        panic!("{} left {a} and {b} sharing one branch argument list in `{}`", s.name, p.fname);
    }
}

/// Two branch destinations holding the same `BlockCall` handle share one
/// value list: an edit of one edge's arguments rewrites the other's
/// (`rangefold` copied a surviving branch's miss edge; `cparm` then
/// stripped it twice). Cranelift's verifier does not look for it, and the
/// printed CLIF cannot show it. Checked under `PLIRON_VERIFY=full`.
pub fn shared_block_call(func: &Function) -> Option<(Inst, Inst)> {
    let mut seen: FxHashMap<cranelift_codegen::ir::BlockCall, Inst> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if let Some(prev) = seen.insert(*bc, i)
                    && prev != i
                {
                    return Some((prev, i));
                }
            }
        }
    }
    None
}

// Late dispatch merge: `edgespec`/`bittab` leave a dispatch block whose
// preds already computed the discriminator it re-tests. Single-pred
// chains splice in via `merge_chains`; the multi-pred case is edgespec's
// own edge threading, which only becomes legal once later passes have
// rebundled the dispatch's uses behind edge args (the `select→icmp`
// discriminant in the pred then folds to `brif` on the raw flag via
// `brif_not`/`brif_argspec`, and `jtround` threads the decided edge).
fn s_mergechain(p: &mut Pipe, an: &mut Analysis) -> usize {
    let prof2 = crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::jumpthread", tracing::Level::INFO);
    let tt = |name: &str, t0: Option<std::time::Instant>| {
        if let (true, Some(t0)) = (prof2, t0) {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::jumpthread", "    mc-{name} {:.3}ms", t0.elapsed().as_secs_f64() * 1e3)
            };
        }
    };
    let mut n = 0;
    // `merge_chains` only inspects `jump` predecessors; the dispatch
    // work below needs a conditional branch. The step gate is `MULTI`,
    // so a jump-only function reaches here — the CONDBR guard keeps
    // the dispatch phases on exactly the functions the old step gate
    // admitted.
    // `merge_chains` only inspects `jump` predecessors; the dispatch
    // work below needs a conditional branch. Cached step-entry bits
    // suffice: `merge_chains` touches jump chains only, so it can
    // neither create CONDBR nor remove JUMP's need here — stale-true
    // bits merely over-admit a no-op scan.
    let mc = an.shape_bits(&p.clctx.func);
    // Shared cfg/domtree epoch across the merge + dispatch fixpoints:
    // adopts `an`'s cached pair (or spare buffers) and restores on exit.
    let mut cd = an.take_cd(&p.clctx.func);
    if crate::pass_enabled("PLIRON_CHAINMERGE") && mc & shape::JUMP != 0 {
        let t0 = prof2.then(std::time::Instant::now);
        jumpthread::merge_chains(&mut p.clctx.func, &mut cd);
        tt("chains", t0);
    }
    let cond = mc & shape::CONDBR != 0;
    if cond && crate::pass_enabled("PLIRON_DISPATCHDUP") {
        let t0 = prof2.then(std::time::Instant::now);
        // Duplicating a dispatch into a jump pred rewires that pred's own
        // jump-preds onto the dispatch — run to fixpoint so multi-hop
        // chains (851/853/854 -> 388 -> 859) fully collapse.
        for _ in 0..6 {
            let k = {
                let (c, d) = cd.get(&p.clctx.func);
                jumpthread::dispatch_dup(&mut p.clctx.func, c, d)
            };
            n += k;
            if k == 0 {
                break;
            }
            cd.stale();
        }
        tt("dup1", t0);
    }
    if cond && pliron_cfg::env_is("PLIRON_JOINTHREAD", "1") {
        let t0 = prof2.then(std::time::Instant::now);
        let k = jumpthread::thread_join_tests_cd(&mut p.clctx.func, &mut cd);
        if k > 0 {
            // The bypassed test block's uses would still count as exports
            // of the merge it tested (`rebind_exports` below).
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            n += k;
            cd.stale();
        }
        tt("jointhread", t0);
    }
    if cond && crate::pass_enabled("PLIRON_EDGESPEC2") {
        if crate::pass_enabled("PLIRON_REBIND") {
            let t0 = prof2.then(std::time::Instant::now);
            n += jumpthread::rebind_exports(&mut p.clctx.func, an, &mut cd);
            tt("rebind", t0);
        }
        let t0 = prof2.then(std::time::Instant::now);
        n += edgespec::run(&mut p.clctx.func, &mut cd);
        tt("espec", t0);
        if crate::pass_enabled("PLIRON_DISPATCHDUP") {
            let t0 = prof2.then(std::time::Instant::now);
            // Edgespec can leave fresh jump preds on small dispatch blocks.
            for _ in 0..6 {
                let k = {
                    let (c, d) = cd.get(&p.clctx.func);
                    jumpthread::dispatch_dup(&mut p.clctx.func, c, d)
                };
                n += k;
                if k == 0 {
                    break;
                }
                cd.stale();
            }
            tt("dup2", t0);
        }
    }
    let t0 = prof2.then(std::time::Instant::now);
    let k = if cond {
        clifpeep::brif_fold(&mut p.clctx.func)
    } else {
        0
    };
    tt("brifold", t0);
    if k > 0 {
        cd.stale();
    }
    n += k;
    if n > 0 {
        let t0 = prof2.then(std::time::Instant::now);
        jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        edgespec::sweep_dead(&mut p.clctx.func);
        cd.stale();
        tt("sweep", t0);
    }
    an.restore_cd(&p.clctx.func, cd);
    if p.dump {
        p.dump("mergechain");
    }
    n
}

// Late single threading round: edge args turned constant by sameargs/celim
// decide merge-block brifs jumpthread's early fixpoint couldn't see.
fn s_jtround(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut total = 0;
    // One `round` can apply at most one export-repair per merge block
    // (the `seen`/`locked` guards), and every repair locks the region it
    // touched. Later dispatch-dup edges decided by constants (the
    // block388 -> block935 disc) need follow-up rounds.
    let mut cd = an.take_cd(&p.clctx.func);
    // NonNull builds lazily inside `round` on the first candidate edge;
    // a round that threads nothing never pays for the fixpoint.
    let mut nn: Option<jumpthread::NonNull> = None;
    // Null tests the first jumpthread left (see `fold_nulls_late`),
    // before the rounds thread the decided edges (`PLIRON_NULLFOLD2=0`
    // disables; on since 2026-11-03).
    if pliron_cfg::env_is("PLIRON_NULLFOLD2", "1") {
        let k = jumpthread::fold_nulls_late_cd(
            &mut p.clctx.func,
            p.nonnull,
            p.derived,
            &p.site_facts,
            &mut cd,
        );
        if k > 0 {
            total += k;
            if p.dump {
                p.dump("nullfold2");
            }
        }
    }
    for i in 0..8 {
        let mut evict = FxHashSet::default();
        let n = {
            let (c, d) = cd.get(&p.clctx.func);
            jumpthread::round(
                &mut p.clctx.func,
                p.nonnull,
                p.derived,
                &p.site_facts,
                &mut nn,
                crate::pass_enabled("PLIRON_DOMCOND"),
                c,
                d,
                Some(&mut evict),
            )
        };
        if n > 0 {
            cd.stale();
            if let Some(nnv) = &mut nn {
                nnv.evict_params(&p.clctx.func, &evict);
            }
        }
        total += n;
        if p.dump {
            p.dump(&format!("jtr{i}"));
        }
        if n == 0 {
            break;
        }
    }
    if total > 0 {
        // Threaded edges strand the merge blocks they bypassed.
        jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        edgespec::sweep_dead(&mut p.clctx.func);
        cd.stale();
    }
    an.restore_cd(&p.clctx.func, cd);
    p.stats.threaded += total;
    total
}

fn s_coldmark(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::coldmark::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("coldmark");
    }
    k
}

fn s_mergejump(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Static block regions (no per-inst map): only merge within one; live
    // regions recompute from the instructions, which is conservative.
    let k = if p.inst_region.is_empty() {
        let br = &p.block_region;
        crate::mergejump::run(&mut p.clctx.func, &|b, c| br.get(&b) == br.get(&c))
    } else {
        crate::mergejump::run(&mut p.clctx.func, &|_, _| true)
    };
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("mergejump");
    }
    k
}

// A `brif` on a block param every incoming edge already decided — see
// `edgeknown`.
fn s_edgeknown(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::edgeknown::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("edgeknown");
    }
    k
}

// Common addends cancelled out of `icmp eq/ne` — see `cmpcancel`.
fn s_cmpcancel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::cmpcancel::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("cmpcancel");
    }
    k
}

fn s_jumpthread(p: &mut Pipe, an: &mut Analysis) -> usize {
    let sh = an.shape_bits(&p.clctx.func);
    let rnn = (!p.region_nn.is_empty()).then(|| jumpthread::RegionNN {
        facts: p.region_nn,
        block_region: p.block_region,
        region_parent: p.region_parent,
    });
    let mut cd = an.take_cd(&p.clctx.func);
    let (n, dead, folds, pmap) = jumpthread::run_rnn_cd(
        &mut p.clctx.func,
        p.nonnull,
        p.derived,
        sh,
        rnn.as_ref(),
        &p.site_facts,
        /* ifconv_tables */ !p.target.cheap_br_table(),
        &mut cd,
    );
    an.restore_cd(&p.clctx.func, cd);
    if !pmap.is_empty() {
        carry_pmap(p, &pmap);
    }
    p.stats.threaded += n;
    p.stats.dead_params += dead;
    p.stats.dominated_folds += folds;
    p.dump("jumpthread");
    n
}

// rustc emits bounds-check `brif`s whose conditions become constants
// once jumpthread folds dominated tests; left in place they make a
// loop read as a long side-exit chain to unroll/punroll/loopvec.
// Fold early so the loop passes see the canonical shape; the late
// `PLIRON_CONSTBR=1` run below still catches constants exposed by
// later passes.
fn s_constbr(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = jumpthread::fold_const_branches(&mut p.clctx.func);
    if k > 0 {
        jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
    }
    k
}

fn s_slotprom(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `PLIRON_SLOTPROM_LT=1`: promoted fields end at their slot's
    // lifetime markers.
    let kills = if env_is("PLIRON_SLOTPROM_LT", "1") {
        slotprom::kills_of(&p.clctx.func, p.lifetimes)
    } else {
        Vec::new()
    };
    // `PLIRON_SLOTPROM_SYNCCOST` (default on since 2026-11-13, `=0` off): block-frequency estimate for the
    // sync cost check, 8x per loop level (to 512x), /8 in cold blocks.
    let weight = (!env_is("PLIRON_SLOTPROM_SYNCCOST", "0")).then(|| {
        let a = an.cfg_dt_la(&p.clctx.func);
        let f = &p.clctx.func;
        f.layout
            .blocks()
            .map(|b| {
                let w = 1u32 << (3 * a.la.loop_level(b).level().min(3));
                (b, if f.layout.is_cold(b) { (w / 8).max(1) } else { w })
            })
            .collect::<rustc_hash::FxHashMap<Block, u32>>()
    });
    let (cfg, _) = an.cfg_dt(&p.clctx.func);
    let k = slotprom::run_lt(
        &mut p.clctx.func,
        cfg,
        p.nocap,
        p.flags.keep_dbg_slots,
        p.dbg_slots,
        &kills,
        weight.as_ref(),
        &p.target,
    );
    p.dump("slotprom");
    k
}

fn s_unroll(p: &mut Pipe, an: &mut Analysis) -> usize {
    unroll_round(p, an, false)
}

fn unroll_probe_on(p: &Pipe) -> bool {
    p.simd && p.flags.loopvec && pliron_cfg::env_is("PLIRON_UNROLL_KEEP_VEC", "1")
}

fn unroll_round(p: &mut Pipe, an: &mut Analysis, pure_only: bool) -> usize {
    // Symbolic cursors: wasm only, a measurement boundary (native was
    // not timed); `PLIRON_UNROLL_SYM_NATIVE=1` (opt-in) on native too.
    let sym = (p.target.is_wasm() || pliron_cfg::env_is("PLIRON_UNROLL_SYM_NATIVE", "1"))
        && pliron_cfg::env_is("PLIRON_UNROLL_SYM", "1");
    let probe = if unroll_probe_on(p) {
        Some(loopvec::VecProbe {
            noalias: p.noalias,
            fname: p.fname,
            cmp64: p.cmp64,
            x64: p.target.is_x64(),
            wc: loopvec_wc(p),
            defer_pre_egraph: !pure_only,
        })
    } else {
        None
    };
    unroll::set_target_x64(p.target.is_x64());
    unroll::set_target_a64(p.target.is_aarch64());
    let k = unroll::run_opts_probe(
        &mut p.clctx.func,
        an,
        p.nonnull,
        p.derived,
        p.prof,
        sym,
        pure_only,
        probe.as_ref(),
    );
    // The skipped loop is now unreachable, and its trip count still
    // flows into dead params/branches; dropping them frees the slot
    // address arithmetic so slot DSE can see the slot doesn't escape.
    if k > 0 && config().enabled("PLIRON_UNROLL_CLEANUP") {
        let ub = jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        let (mut dp, mut di) = (0, 0);
        // Everything the loop runs keeps predecessor sets: param drops
        // shrink edge args, `fold_same_target_brifs` rewrites in place,
        // and `remove_dead_insts` can't reach terminators.
        let ucfg = ControlFlowGraph::with_function(&p.clctx.func);
        for _ in 0..4 {
            let p2 = jumpthread::remove_dead_params(&mut p.clctx.func, &ucfg)
                + jumpthread::fold_same_target_brifs(&mut p.clctx.func);
            let i = jumpthread::remove_dead_insts(&mut p.clctx.func, true);
            (dp, di) = (dp + p2, di + i);
            if p2 + i == 0 {
                break;
            }
        }
        if crate::config::tracing_on()
            && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unroll", "unroll cleanup {}: {ub} blocks, {dp} params, {di} insts",
                    p.fname
                )
            };
        }
    }
    if k > 0
        && crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unroll", "unroll {k} {}", p.fname)
        };
    }
    p.dump("unroll");
    k
}

// `PLIRON_UNROLL2=1` (opt-in): `unroll` once more after the first
// `loadfwd`/`egraph`, for the small loops whose trip only becomes
// constant there. nalgebra's `gemm` for a 2x3 times 3x2 product tests
// `!beta.is_zero()` inside its column loop on a `beta` that sits in a
// stack slot until `loadfwd` forwards the `0.0` stored into it, so the
// early `unroll` finds the trip undecided and the six loops of every
// small matrix product stay (rapier2d's soft-body FEM assembly, the
// dsa `game_asteroids` row). When it unrolls anything, the steps that
// clean up after the early `unroll` run again on the straight-line
// result: `loadfwd` (the per-element stores become values), `slotprom`,
// `dse` and the `egraph`.
fn s_unroll3(p: &mut Pipe, an: &mut Analysis) -> usize {
    let probe = if unroll_probe_on(p) {
        Some(loopvec::VecProbe {
            noalias: p.noalias,
            fname: p.fname,
            cmp64: p.cmp64,
            x64: p.target.is_x64(),
            wc: loopvec_wc(p),
            defer_pre_egraph: false,
        })
    } else {
        None
    };
    unroll::set_target_x64(p.target.is_x64());
    unroll::set_target_a64(p.target.is_aarch64());
    let k = unroll::run_late_probe(&mut p.clctx.func, an, p.nonnull, p.derived, p.prof, probe.as_ref());
    if k > 0 {
        if config().enabled("PLIRON_UNROLL_CLEANUP") {
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            let ucfg = ControlFlowGraph::with_function(&p.clctx.func);
            for _ in 0..4 {
                let p2 = jumpthread::remove_dead_params(&mut p.clctx.func, &ucfg)
                    + jumpthread::fold_same_target_brifs(&mut p.clctx.func);
                let i = jumpthread::remove_dead_insts(&mut p.clctx.func, true);
                if p2 + i == 0 {
                    break;
                }
            }
        }
        p.dump("unroll3");
    }
    k
}

fn s_unroll2(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Loops with a call or a `black_box` stay (`unroll::run_opts`).
    let mut k = unroll_round(p, an, true);
    // `PLIRON_UNROLL2_BUNROLL=<body>` (opt-in): then `bunroll` with nested
    // loops allowed (`bunroll::run_late`) for the constant-bound loops whose
    // body branches on data, and `unroll` again for the inner loops the
    // copies' constant IVs decide.
    static LB: pliron_cfg::EnvMemo<usize> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_UNROLL2_BUNROLL").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    if *LB > 0 {
        if k > 0 {
            an.bump(&p.clctx.func, shape::CREATED);
        }
        // Outer loops first: a copy's inner loops have constant bounds
        // for the next round (three rounds: a nest of three).
        for _ in 0..3 {
            let b = bunroll::run_late(&mut p.clctx.func, an, *LB, 32);
            if b == 0 {
                break;
            }
            an.invalidate(&mut p.clctx.func);
            an.bump(&p.clctx.func, shape::CREATED);
            // The tails the last copies no longer continue into.
            jumpthread::fold_const_branches(&mut p.clctx.func);
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            an.bump(&p.clctx.func, shape::CREATED);
            k += b;
        }
        if k > 0 {
            k += unroll_round(p, an, true);
        }
    }
    if k == 0 {
        return 0;
    }
    an.bump(&p.clctx.func, shape::CREATED);
    // `PLIRON_UNROLL_NULLFOLD=1` (opt-in): the copies' `p + k` null tests
    // (an unrolled slice iterator's `Some` arm) fold where `NonNull` can
    // prove them, after the constant selects `unroll` left go; the rest
    // (the egraph rewrites `p + 4 == 0` to `p == -4`) fold below by the
    // top-page rule.
    if unroll2_nullfold() {
        if jumpthread::fold_const_selects(&mut p.clctx.func) > 0 {
            an.invalidate(&p.clctx.func);
        }
        // `PLIRON_VEC_NNTHREAD=1` (opt-in): a zip's join that re-tests the
        // dominating `i < n` (`Some(p)` or `None`) is threaded first, so the
        // copy's `Option` test reads `base + k*i`, which the `ext` null
        // proof takes from its (deleted) inbounds base.
        if p.simd && vec_nnthread() {
            let (cfg, dt) = an.cfg_dt(&p.clctx.func);
            if crate::brthread::run(&mut p.clctx.func, cfg, dt) > 0 {
                an.invalidate(&p.clctx.func);
            }
            k += s_nfold2(p, an);
        }
        let mut cd = an.take_cd(&p.clctx.func);
        let n = jumpthread::fold_nulls_late_cd(
            &mut p.clctx.func,
            p.nonnull,
            p.derived,
            &p.site_facts,
            &mut cd,
        );
        an.restore_cd(&p.clctx.func, cd);
        if n > 0 {
            an.invalidate(&p.clctx.func);
            k += n;
            if p.dump {
                p.dump("unroll2-nullfold");
            }
        }
    }
    if p.flags.get(FlagId::Loadfwd) {
        s_loadfwd(p, an);
        an.bump(&p.clctx.func, shape::CREATED);
    }
    if config().enabled("PLIRON_SLOTPROM") && an.shape_bits(&p.clctx.func) & shape::MEM != 0 {
        s_slotprom(p, an);
        an.bump(&p.clctx.func, u32::MAX);
    }
    if p.flags.get(FlagId::Dse) && an.shape_bits(&p.clctx.func) & shape::STORE != 0 {
        s_dse(p, an);
        an.bump(&p.clctx.func, shape::CREATED);
    }
    if config().enabled("PLIRON_EGRAPH") {
        s_egraph(p, an);
    }
    // The tests the egraph rewrote to `p == -k` (see above) fold here.
    if unroll2_nullfold() && !p.target.is_wasm() {
        let cfg = ControlFlowGraph::with_function(&p.clctx.func);
        let n = jumpthread::fold_top_page_tests(&mut p.clctx.func, &cfg);
        if n > 0 {
            jumpthread::fold_const_branches(&mut p.clctx.func);
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            an.invalidate(&p.clctx.func);
            k += n;
            if p.dump {
                p.dump("unroll2-toppage");
            }
        }
        // Loads the first `loadfwd` rewrote through a copy (an
        // `array::IntoIter`'s words) forward from the original stores now.
        if p.flags.get(FlagId::Loadfwd) {
            s_loadfwd(p, an);
            an.bump(&p.clctx.func, shape::CREATED);
        }
    }
    k
}

fn s_bunroll(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = bunroll::run(&mut p.clctx.func, an);
    if k > 0 {
        an.invalidate(&mut p.clctx.func);
    }
    p.dump("bunroll");
    k
}

fn s_bunroll_rel(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = bunroll::run_rel(&mut p.clctx.func, an);
    if k > 0 {
        an.invalidate(&mut p.clctx.func);
        jumpthread::fold_const_branches(&mut p.clctx.func);
        jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        an.invalidate(&mut p.clctx.func);
    }
    p.dump("bunroll_rel");
    k
}

fn s_unreach(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let (fold, phi) = unreach::modes(p.target.is_wasm(), p.target.is_x64(), |k| {
        pliron_cfg::env_is(k, "1")
    });
    let k = unreach::run_with(&mut p.clctx.func, fold, phi);
    p.stats.unreached += k;
    k
}

/// Whether `vrp0`/`unreach0` run: wasm, or native with
/// `PLIRON_UNREACH_EARLY_NATIVE=1` (opt-in, measurement: native has no
/// range assumes, only `unreachable_unchecked` arms).
fn unreach_early(p: &Pipe) -> bool {
    p.target.is_wasm() || pliron_cfg::env_is("PLIRON_UNREACH_EARLY_NATIVE", "1")
}

/// `unreach` ahead of jumpthread, in functions with an assume edge.
/// Wasm only: the frontend emits range assumes there only
/// (`PLIRON_ASSUME_RANGE`, measured on wasm).
fn s_unreach0(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !unreach_early(p) || !unreach::has_assume_edge(&p.clctx.func) {
        return 0;
    }
    let k = s_unreach(p, an);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("unreach0");
    }
    k
}

fn s_clifpeep(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::run(&mut p.clctx.func, p.target.is_x64());
    p.stats.peeped += k;
    k
}

fn s_stepcmp(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::stepcmp(&mut p.clctx.func)
}

fn s_carrychain(p: &mut Pipe, an: &mut Analysis) -> usize {
    // i128 on wasm legalizes to pairs of i64 ops — strictly worse than
    // the select the chain replaces.
    if p.target.is_wasm() {
        return 0;
    }
    let k = clifpeep::carrychain(&mut p.clctx.func);
    note_i128_mint(p, an, k > 0);
    k
}

fn s_mulcarry(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::mulcarry(&mut p.clctx.func)
}

fn s_selchain(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::selchain(&mut p.clctx.func)
}

fn s_foldcommon(p: &mut Pipe, _an: &mut Analysis) -> usize {
    foldcommon::run(&mut p.clctx.func)
}

fn s_tailmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = tailmerge::run(&mut p.clctx.func);
    p.stats.merged += k;
    k
}

fn s_tailmergep(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = if pliron_cfg::env_is("PLIRON_TMPARAM_NOLOOP", "1") {
        let lp = an.cfg_dt_la(&p.clctx.func).la;
        let skip: rustc_hash::FxHashSet<_> = p
            .clctx
            .func
            .layout
            .blocks()
            .filter(|&b| lp.innermost_loop(b).is_some())
            .collect();
        tailmergep::run_with_skip(&mut p.clctx.func, Some(&skip))
    } else {
        tailmergep::run(&mut p.clctx.func)
    };
    p.stats.merged += k;
    k
}

fn s_taildup_impl(p: &mut Pipe, latch_scan: bool) -> usize {
    let mut k = taildup::run(&mut p.clctx.func, p.prof);
    if latch_scan && p.target.is_x64() && pliron_cfg::env_is("PLIRON_TAILDUP_LATCH", "1") {
        k += taildup::run_latch(&mut p.clctx.func, p.prof);
    }
    p.stats.dupd += k;
    k
}

fn s_taildup(p: &mut Pipe, _an: &mut Analysis) -> usize {
    s_taildup_impl(p, false)
}

fn s_taildup_scan(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // `PLIRON_TAILDUP_LATCH` adds one selective x64 back-edge isolation
    // scan to the late ordinary round; it must not replace the ordinary
    // round (plain return-tail duplication exposes fib's tail-recursive
    // shape). taildup3 is late enough for the scan latch to have shrunk
    // below the candidate cap and still early enough that webmerge and
    // the recurrence cleanup can use the isolated edge. Keeping this to
    // one round avoids tripling taildup's compile-time cost.
    s_taildup_impl(p, true)
}

// Late fixpoint for the post-egraph run: cloning a merge block into a
// `jump` pred can turn that pred into a fresh small merge candidate
// (the chars decode loop's `block91`), so a second round reaches the
// edge the first couldn't.
fn s_taildup4(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let mut k = taildup::run(&mut p.clctx.func, p.prof);
    for _ in 0..3 {
        let r = taildup::run(&mut p.clctx.func, p.prof);
        if r == 0 {
            break;
        }
        k += r;
    }
    p.stats.dupd += k;
    k
}

// x64-only latch isolation: the same small fixpoint, restricted to
// latch merges. aarch64 intentionally keeps the historical default —
// post-index addressing already owns the scan-loop increment there, and
// the wide clone set measured badly on chars_alpha.
fn s_taildup_latch(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.target.is_x64() {
        return 0;
    }
    let mut k = taildup::run_latch(&mut p.clctx.func, p.prof);
    for _ in 0..3 {
        let r = taildup::run_latch(&mut p.clctx.func, p.prof);
        if r == 0 {
            break;
        }
        k += r;
    }
    p.stats.dupd += k;
    k
}

// `f(a) + f(b)`-style recursion → accumulate the first call and
// loop on the second's args (LLVM TRE); before loadfwd/licm so
// they can still hoist out of the new back-edge.
fn s_tailrec(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = tailrec::run(&mut p.clctx.func, p.func_id);
    if k > 0 && p.dump {
        p.dump("tailrec");
    }
    k
}

// Slot loads of bytes constant stores in the same block just wrote
// (`slotconst`: stdarch's NEON constants built through memory).
fn s_slotconst(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::slotconst::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("slotconst");
    }
    k
}

// 128-bit integer identities with `iconcat` constants
// (`clifpeep::i128_identities`), ahead of the egraph.
fn s_i128id(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::i128_identities(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("i128id");
    }
    k
}

// 128-bit integer operations on word halves (`wide128`), ahead of the
// egraph so it folds the halves.
fn s_wide128(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::wide128::run(&mut p.clctx.func, p.target.mulhi64());
    if k > 0 && p.dump {
        p.dump("wide128");
    }
    k
}

fn s_loadfwd(p: &mut Pipe, an: &mut Analysis) -> usize {
    let prof = crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::loadfwd", tracing::Level::INFO);
    let t = prof.then(std::time::Instant::now);
    // The dataflow only ever forwards a `load` (every `Fwd` is pushed
    // on a load arm) — without one, the CFG/RPO/proot/iso setup and
    // the fixpoint can produce nothing.
    if an.shape_bits(&p.clctx.func) & shape::LOAD != 0 {
        loadfwd::LF_DUMP.with(|c| c.set(p.dump));
        loadfwd::LF_SYM.with(|n| *n.borrow_mut() = p.fname.to_string());
        loadfwd::LF_VEC.with(|c| c.set(vec_loadfwd_target(p)));
        loadfwd::LF_X64.with(|c| c.set(p.target.is_x64()));
        let breg_now = live_block_region(p);
        let uses = an.uses_cached(&p.clctx.func);
        let (cfg, pf, ps) = an.lf_inputs(&p.clctx.func);
        p.stats.forwarded += loadfwd::run_deref(
            &mut p.clctx.func,
            cfg,
            pf,
            ps,
            p.noalias,
            p.scoped_na,
            p.invariant,
            p.operand_frozen,
            &breg_now,
            p.region_parent,
            p.nowrite,
            p.call_frozen,
            p.nocap,
            p.wclean,
            p.deref,
            uses,
        );
    }
    if let Some(t) = t {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::loadfwd", "    lf-run {:?}", t.elapsed())
        };
    }
    if p.flags.slot_dse {
        // A load whose only user was a removed dead store keeps its own
        // slot alive, so alternate the two until nothing changes.
        let has_store = an.shape_bits(&p.clctx.func) & shape::STORE != 0;
        for i in 0..4 {
            let t = prof.then(std::time::Instant::now);
            if has_store {
                p.stats.slot_dse += loadfwd::dead_slot_stores(&mut p.clctx.func);
            }
            if let Some(t) = t {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::loadfwd", "    lf-dss[{i}] {:?}", t.elapsed())
                };
            }
            let t = prof.then(std::time::Instant::now);
            let n = if config().enabled("PLIRON_DEAD_LOADS") {
                jumpthread::remove_dead_insts(
                    &mut p.clctx.func,
                    config().enabled("PLIRON_DEAD_PURE"),
                )
            } else {
                0
            };
            if let Some(t) = t {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::loadfwd", "    lf-rdi[{i}] {n} {:?}", t.elapsed())
                };
            }
            if n == 0 {
                break;
            }
        }
    }
    p.dump("loadfwd");
    0
}

fn s_dse(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = dse::run(
        &mut p.clctx.func,
        p.noalias,
        p.scoped_na,
        p.nowrite,
        p.call_frozen,
        p.nounwind,
        an,
        p.cur_step,
        p.fname,
    );
    if k > 0 && p.dump {
        p.dump("dse");
    }
    k
}

// Upstream Cranelift's egraph pass: GVN + ISLE cprop/remat rules +
// redundant-load elimination + egraph LICM. On by default since 11-04
// (`PLIRON_EGRAPH=0` disables): with the clone log, the site facts and
// the boundary re-canonicalization it is neutral on the held-out set
// (1.004 [1.000, 1.008] alone, 1.000 [0.996, 1.005] with the second
// round and the migrated rules), and it is the home of the pure rules
// (docs/codegen-plan.md "Direction").
// Upstream's egraph doesn't know `try_call` (it predates EH), so
// functions with invokes are skipped entirely.
fn s_egraph(p: &mut Pipe, an: &mut Analysis) -> usize {
    use cranelift_codegen::ir::Opcode;
    // Diagnosed on the way to making this step a default (docs/
    // codegen-plan.md "Direction", step 0): on the wasm path the pass's
    // own verifier ran with the bookkeeping host ISA and rejected i32
    // pointers, so it verifies with flags only there (the egraph itself
    // never reads the ISA); and an unreachable block left behind by an
    // earlier pass (`return_call` then a dead `return v2`, rusttailcc at
    // O0) kept a use of a pure value the egraph had lifted out of the
    // layout, so unreachable code goes first.
    // `try_call` functions were skipped ("upstream's egraph doesn't know
    // try_call") until 11-03: the vendored egraph's value mapping covers
    // exception tables, and with the skip lifted the gate's unwinding
    // stanzas and fuzz pass; on rust-compression it covers 994 of 925+
    // functions instead of 850 and halves the late sweep's survivors
    // again. `PLIRON_EGRAPH_SKIP_TRYCALL=1` restores the skip.
    set_div64_keep(p);
    let skip_try = pliron_cfg::env_is("PLIRON_EGRAPH_SKIP_TRYCALL", "1");
    let unsupported = skip_try
        && p
            .clctx
            .func
            .layout
            .blocks()
            .flat_map(|b| p.clctx.func.layout.block_insts(b))
            .any(|i| {
                matches!(
                    p.clctx.func.dfg.insts[i].opcode(),
                    Opcode::TryCall | Opcode::TryCallIndirect
                )
            });
    let mut eff = 0u32;
    if pliron_cfg::env_is("PLIRON_CLIF_UNDEF", "1") {
        let k = crate::undefphi::materialize_non_edge_undefs(&mut p.clctx.func);
        if k > 0 {
            eff |= effect::VALUE | effect::CONST;
            p.log("undef-mat", k);
        }
    }
    if unsupported || !p.clctx.egraph_safe() {
        an.last_effects = Some(eff);
        return 0;
    }
    // The egraph's `urem`/`udiv` rules emit a full-width magic multiply.
    // On wasm, `umulhi.i64` is ~20 ops and `divconst` would rather narrow
    // a dividend proved `< 2^32` — the `i % 5` of `for i in 0..1e8` —
    // to `umulhi.i32`. That narrowing never sees the `urem` if the
    // egraph runs first (parse_only's loop header). Expand while the
    // `urem` and the loop-exit bound are both still there.
    if !p.target.mulhi64() && divconst::run(&mut p.clctx.func, true) > 0 {
        eff |= effect::VALUE | effect::CONST;
    }
    // PLIRON_EGRAPH_IMULCAP=1 (opt-in, wasm): egraph2 sinks a peeled
    // digit Horner into every `len==k` early-exit (parse_only 15→45
    // `i32.mul`, TF `madd` 15→50). When a body already has a shared
    // unroll's worth of `imul`s and the pass more than doubles them,
    // keep the pre-egraph body — closer to LLVM's progressive chain.
    // Rematted arms still win some V8 layouts; measure with
    // `harness/v8/` before default-on.
    // Measured on wasm only.
    let imulcap = p.target.is_wasm() && pliron_cfg::env_is("PLIRON_EGRAPH_IMULCAP", "1");
    let imul_before = imulcap
        .then(|| {
            p.clctx
                .func
                .layout
                .blocks()
                .flat_map(|b| p.clctx.func.layout.block_insts(b))
                .filter(|&i| p.clctx.func.dfg.insts[i].opcode() == Opcode::Imul)
                .count()
        })
        .unwrap_or(0);
    let snap = (imulcap && (8..64).contains(&imul_before)).then(|| p.clctx.func.clone());
    let mut cp = ControlPlane::default();
    // The egraph indexes values directly; our passes leave
    // `Value` aliases it doesn't resolve.
    p.vfacts.retarget_aliases(&p.clctx.func);
    p.clctx.func.dfg.resolve_all_aliases();
    p.clctx.compute_cfg();
    p.clctx.compute_domtree();
    let flags = p.isa.flags().clone();
    let eu_s0 = (
        p.clctx.func.dfg.num_insts(),
        p.clctx.func.dfg.num_values(),
        p.clctx.func.dfg.num_blocks(),
        p.clctx.func.layout.blocks().count(),
    );
    let eu = if !p.target.own_isa() {
        p.clctx.eliminate_unreachable_code(&flags)
    } else {
        p.clctx.eliminate_unreachable_code(p.isa)
    };
    eu.unwrap_or_else(|e| {
        let detail = match &e {
            cranelift_codegen::CodegenError::Verifier(errs) => {
                cranelift_codegen::print_errors::pretty_verifier_error(&p.clctx.func, None, errs.clone())
            }
            _ => format!("{e}
{}", p.clctx.func.display()),
        };
        panic!("pre-egraph cleanup broke `{}`: {detail}", p.fname)
    });
    let eu_s1 = (
        p.clctx.func.dfg.num_insts(),
        p.clctx.func.dfg.num_values(),
        p.clctx.func.dfg.num_blocks(),
        p.clctx.func.layout.blocks().count(),
    );
    if eu_s1 != eu_s0 {
        eff |= effect::CFG;
    }
    p.clctx.compute_cfg();
    p.clctx.compute_domtree();
    let r = if !p.target.own_isa() {
        p.clctx.egraph_pass(&flags, &mut cp)
    } else {
        p.clctx.egraph_pass(p.isa, &mut cp)
    };
    r.unwrap_or_else(|e| {
        let detail = match &e {
            cranelift_codegen::CodegenError::Verifier(errs) => {
                cranelift_codegen::print_errors::pretty_verifier_error(&p.clctx.func, None, errs.clone())
            }
            _ => format!("{e}\n{}", p.clctx.func.display()),
        };
        panic!("egraph broke `{}`: {detail}", p.fname)
    });
    let ee = p.clctx.egraph_effects;
    if ee & cranelift_codegen::Context::EGRAPH_EFF_CFG != 0 {
        eff |= effect::CFG;
    }
    if ee & cranelift_codegen::Context::EGRAPH_EFF_MEM != 0 {
        eff |= effect::MEM;
    }
    if ee & cranelift_codegen::Context::EGRAPH_EFF_SKEL != 0 {
        eff |= effect::CFG | effect::MEM | effect::ADDR | effect::CONST | effect::CALL | effect::VALUE;
    }
    if ee & cranelift_codegen::Context::EGRAPH_EFF_PURE != 0 {
        eff |= effect::VALUE;
    }
    if let Some(before) = snap {
        let imul_after = p
            .clctx
            .func
            .layout
            .blocks()
            .flat_map(|b| p.clctx.func.layout.block_insts(b))
            .filter(|&i| p.clctx.func.dfg.insts[i].opcode() == Opcode::Imul)
            .count();
        if imul_after > imul_before.saturating_mul(2) {
            p.clctx.func = before;
        }
    }
    // Re-canonicalize at the boundary: the egraph folds `brif (icmp ne
    // x, 0)` to `brif x`, and every pliron pass that reasons about a
    // branch (celim, bcheck, rangefold, edgespec, the null folds) keys
    // on the compare. serde_json's `serialize_str` kept its per-byte
    // remaining-length check (`sub; cbz` per iteration, json 1.10x)
    // because celim never saw `len - i != 0` as a compare. A branch on
    // a wider-than-i8 integer can only be the folded form (pliron's
    // conditions are i8), so spell the compare back out.
    // `PLIRON_EGRAPH_RECANON=0` leaves the egraph's spelling.
    if !pliron_cfg::env_is("PLIRON_EGRAPH_RECANON", "0") {
        let k = egraph_recanon(&mut p.clctx.func);
        if k > 0 {
            eff |= effect::VALUE;
            p.log("egraph-recanon", k);
        }
    }
    // The egraph re-elaborates pure values under new numbers and merges
    // or rewrites others; facts keyed on the originals (derived,
    // non-null, noalias, frozen, deref) would die with them: brotli's
    // byte-compare loop kept its zip niche test because the stepped
    // pointer's inbounds mark sat on a value the egraph had replaced,
    // and the late null fold could not prove it. Carry every
    // `(survivor, original)` pair the pass recorded, one map per
    // "layer" so an original cloned into several survivors reaches all
    // of them (`carry_pmap` copies facts of the key to its value).
    // `PLIRON_EGRAPH_CARRY=0` disables.
    let renames = std::mem::take(&mut p.clctx.egraph_renames);
    if crate::config::tracing_on() && pliron_cfg::tracing_on() {
        tracing::info!(
            target: "pliron::stats",
            "egraph-carry renames={} derived={} nonnull={} {} derived-keys={:?} nonnull-keys={:?} renames={:?}",
            renames.len(),
            p.derived.len(),
            p.nonnull.len(),
            p.fname,
            if p.derived.len() <= 12 { p.derived.iter().map(|(k, v)| (k, *v)).collect::<Vec<_>>() } else { Vec::new() },
            if p.nonnull.len() <= 12 { p.nonnull.iter().copied().collect::<Vec<_>>() } else { Vec::new() },
            if renames.len() <= 40 { renames.clone() } else { Vec::new() }
        );
    }
    if !pliron_cfg::env_is("PLIRON_EGRAPH_CARRY", "0") {
        p.renames.extend(renames);
    }
    // The egraph populated cfg/domtree; later passes don't maintain
    // them, so drop them rather than leave stale-but-"valid" state
    // that `compile`'s initial verify would check.
    p.clctx.cfg.clear();
    p.clctx.domtree.clear();
    p.dump("egraph");
    an.last_effects = Some(eff);
    if eff != 0 {
        p.log("egraph-changed", 1);
    } else {
        p.log("egraph-noop", 1);
    }
    // 1 = the egraph ran on this function (`egraph 1 <fn>` under
    // PLIRON_STATS: the migration's coverage denominator).
    1
}

// Loop-carried load reuse: sibling to indvars since it grows
// stepped header params the same machinery produces.
fn s_ldrot(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Wasm rotates i64 adjacent pairs (`PLIRON_LDROT_PAIR=0` off).
    // Native does not. That split is the older native measurement
    // recorded on the skip in `rot_loop`: rotating `v[i]`/`v[i-1]`
    // hides the pair from `loopvec` and cost ~17% on native sortw's
    // run scan. This session did not re-time native. The flag also
    // carries the isolated-stack-store exception, which was timed
    // only on wasm, so native's any-store bail stays as it was.
    // Only i64 on wasm: that is the pair the sortw wall time moved.
    // Other widths were not timed alone — the wasm build that
    // rotated every width also had `PLIRON_ASSUME_RANGE` and lost
    // chars_ascii, and those two were not split.
    // `PLIRON_LDROT_PAIRN` (default on, `=0` off) extends it to native:
    // sortw's descending-run scan drops ~10% (200k-long `v[i]`/`v[i-1]`
    // chain becomes a carried pair); the rest of the suite is flat. The
    // earlier loopvec-hides-the-pair loss does not reproduce — the scan
    // is scalar either way.
    let pairs = config().enabled("PLIRON_LDROT_PAIR")
        && (p.target.is_wasm() || env_is("PLIRON_LDROT_PAIRN", "1"));
    let k = indvars::rotld(&mut p.clctx.func, an, pairs);
    // Rotation drops the carried load's address chain; its leftover
    // `base + (iv-1)*s` computation is then dead, and a second indvars
    // round can step the remaining address into a param and evict the
    // shared base from the loop.
    if k > 0 && p.flags.indvars && config().enabled("PLIRON_INDUCT2") && bisect("indvars2") {
        an.invalidate(&p.clctx.func);
        indvars::run(&mut p.clctx.func, an, &p.target, p.derived);
    }
    k
}

/// Drop/demote site-scoped value facts on instructions speculatively hoisted
/// out of their original block (e.g. by LICM hoisting a `!nonnull` load out of
/// an enum-variant arm into a loop preheader).
///
/// Leaving a speculated `!nonnull` load in `p.nonnull` lets a later `loadfwd2`
/// CSE the loop's raw discriminant load with the hoisted load, after which
/// `edgespec`/`nullfold2` folds away the niche variant arm (observed in
/// `rapier3d::dynamics::ccd::sweeps::sweep_fast_body`, deleting `FullBvh`).
/// When `at_block_head` is true, `nonnull` and `derived` are demoted into
/// `p.site_facts` anchored at `orig_block`, preserving guarded-arm null folds
/// without poisoning the preheader or sibling arms; `vfacts` load ranges and
/// `nuw`/`nsw` flags are dropped outright.
fn demote_speculated(p: &mut Pipe, speculated: &FxHashMap<Inst, (Block, bool)>) {
    use cranelift_codegen::ir::ProgramPoint;
    for (&inst, &(orig_block, at_block_head)) in speculated {
        for &v in p.clctx.func.dfg.inst_results(inst) {
            if p.nonnull.remove(&v) && at_block_head {
                p.site_facts.add_nonnull(v, ProgramPoint::Block(orig_block));
            }
            if let Some(base) = p.derived.remove(&v) && at_block_head {
                p.site_facts.add_derived(v, base, ProgramPoint::Block(orig_block));
            }
            p.vfacts.range.remove(&v);
            p.vfacts.nw.remove(&v);
            p.vfacts.gep_nuw.remove(&v);
        }
    }
}

fn s_licm(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `PLIRON_LICM_DOMCOND=1`: fold branches a dominating check decides
    // before LICM looks for escapes. regex's `follow_epsilons` asserts
    // `len < cap` and then tests `len == cap` for `Vec::push`'s grow call,
    // which takes `q`; the dead call left `q` escaped, so none of its
    // fields were promoted and every loop iteration reloaded five of them.
    // `celim` folds the test, but only after the last LICM.
    let mut dom_folds = 0usize;
    if pliron_cfg::env_is("PLIRON_LICM_DOMCOND", "1") && config().enabled("PLIRON_DOMCOND") {
        let (cfg, dt) = an.cfg_dt(&p.clctx.func);
        let folds = jumpthread::fold_dominated_conds_at(&mut p.clctx.func, cfg, dt);
        if folds > 0 {
            dom_folds = folds;
            p.stats.dominated_folds += folds;
            if jumpthread::fold_const_branches(&mut p.clctx.func) > 0 {
                jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            }
            an.invalidate(&p.clctx.func);
        }
    }
    // No loop, nothing to hoist: `run_spec` would build the function-wide
    // escape and provenance analyses (and this step the live regions)
    // before finding the loop list empty and returning 0. 71% of
    // polars_core's functions have no loop.
    if an.cfg_dt_la(&p.clctx.func).la.loops().next().is_none() {
        return dom_folds;
    }
    let breg_now = live_block_region(p);
    let no_nocap = FxHashMap::default();
    let mut speculated: FxHashMap<Inst, (Block, bool)> = FxHashMap::default();
    let k = licm::run_spec(
        &mut p.clctx.func,
        an,
        p.noalias,
        p.scoped_na,
        p.deref,
        p.nowrite,
        p.call_frozen,
        p.nounwind,
        p.scoped,
        &breg_now,
        p.region_parent,
        p.operand_frozen,
        if pliron_cfg::env_is("PLIRON_LICM_NCC", "1") { p.nocap } else { &no_nocap },
        pliron_cfg::env_is("PLIRON_LICM_NASHEL", "1"),
        // Measured on wasm only (hmget under single-caller inlining;
        // docs/history/2026-11-16-licm-gte.md).
        licm::LicmOpts {
            press_off: p.target.is_wasm() && pliron_cfg::env_is("PLIRON_LICM_NOPRESS_WASM", "1"),
            gte: p.target.is_wasm() && pliron_cfg::env_is("PLIRON_LICM_GTE_WASM", "1"),
            slotprov: p.target.is_wasm() && pliron_cfg::env_is("PLIRON_LICM_SLOTPROV_WASM", "1"),
            int_regs: p.target.int_regs_alloc().map(|(n, _)| n),
        },
        Some(&mut speculated),
    );
    if !speculated.is_empty() {
        demote_speculated(p, &speculated);
    }
    // Hoisting can expose `base + iv` adds whose base was loop-internal
    // at indvars time; stepping them into params evicts the base's live
    // range from the loop.
    if k > 0 && p.flags.indvars && config().enabled("PLIRON_INDUCT2") && bisect("indvars2") {
        an.invalidate(&p.clctx.func);
        // The state the second indvars round starts from, for replays.
        if p.dump {
            p.dump("licm (before indvars2)");
        }
        indvars::run(&mut p.clctx.func, an, &p.target, p.derived);
    }
    if k > 0 && p.dump {
        p.dump("licm");
    }
    dom_folds + k
}

/// Skip `licm3` when `licm2` made no change and no mutating step between
/// `licm2` and `licm3` fired (or changed IR size). Note: gating solely on
/// `punroll` firing is NOT byte-identical (`10/16` `regex-automata` CGUs and
/// `2/16` `syn` CGUs differ because `looprot`/`brifsel`/`ivalign`/etc. expose
/// non-`punroll` hoists). `PLIRON_LICM3_GATE=0` disables the skip.
fn s_licm3(p: &mut Pipe, an: &mut Analysis) -> usize {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| !pliron_cfg::env_is("PLIRON_LICM3_GATE", "0"));
    if *ON && an.licm2_idle.take() == Some(an.change_ver) {
        return 0;
    }
    an.licm2_idle = None;
    s_licm(p, an)
}

// Rebase descending counted ivs (`(0..n).rev()`) to ascending so
// loopidiom/loopvec see the canonical `0..bound` count shape.
fn s_revnorm(p: &mut Pipe, an: &mut Analysis) -> usize {
    revnorm::run(&mut p.clctx.func, an)
}

fn s_loopidiom(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `PLIRON_IDIOM_PASSTHRU=1|0` on any target, else `_A64` on aarch64.
    let passthru = match pliron_cfg::env_get("PLIRON_IDIOM_PASSTHRU") {
        Some(v) => v == "1",
        None => p.target.is_aarch64() && pliron_cfg::env_is("PLIRON_IDIOM_PASSTHRU_A64", "1"),
    };
    loopidiom::run_with(&mut p.clctx.func, an, p.noalias, p.tcfg, p.fname, Some(p.vfacts), passthru)
}

// The Hacker's Delight trailing-zeros loop `lb=1; while n%(lb*2)==0
// {lb*=2}` is `n & -n` — a band in place of a urem per trailing zero
// (the effectful-egraph paper's case study; LLVM and GCC both miss it).
fn s_lowbit(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = lowbit::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("lowbit");
    }
    k
}

// Hacker's Delight §5-1 Kernighan popcount loop `while x != 0 { x &= x - 1;
// c += 1 }` -> `c0 + popcnt(x0)` (with zero-trip `select` on unguarded
// rotated loops). Disjoint from `lowbit` (which requires `urem`/`srem`).
fn s_popcntloop(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = popcntloop::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("popcntloop");
    }
    k
}

// Hacker's Delight §5-1 (Fig. 5-2) SWAR popcount -> `popcnt(x)` when the
// target lowers `popcnt` cheaper than inline SWAR (AArch64 NEON, x86-64 with
// `has_popcnt && has_sse42`).
fn s_popcntswar(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = popcntswar::run(
        &mut p.clctx.func,
        popcntswar::has_fast_popcnt(p.target, p.isa),
    );
    if k > 0 && p.dump {
        p.dump("popcntswar");
    }
    k
}

// Hacker's Delight §5-3 / §5-4 `clz`/`ctz` loop idioms -> `clz`/`ctz` when
// nonzero (and initial bit-0/MSB guard for rotated forms) is proven on entry.
fn s_ctzclzloop(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = ctzclzloop::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("ctzclzloop");
    }
    k
}

// A second ifconv round: loadfwd/egraph dedup re-loaded predicate
// operands that made jumpthread's arm blocks non-pure, leaving
// `filter(pred)` range-check diamonds folded only now that they're
// pure forwarders. Flattening them to `select` chains is what lets
// loopvec see the count-if/conditional-update shapes.
fn s_ifconv2(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Carried-constant params (`RangeInclusive`'s exhausted flag
    // — a self-edge param fed a literal at entry) fold here so
    // the dispatch arms they drive die before flattening
    // (`PLIRON_CPARM`). The `CONDBR | BPARAM` step gate covers its
    // webmerge (BPARAM) and const-sweep (CONDBR) halves.
    let mut cparm_k = 0usize;
    if config().enabled("PLIRON_CPARM") {
        let (k, pmap) = pliron_cfg::asite!("ifconv2::cparm", || {
            clifpeep::cparm(&mut p.clctx.func)
        });
        cparm_k = k;
        if !pmap.is_empty() {
            carry_pmap(p, &pmap);
        }
        if k > 0 {
            an.invalidate(&p.clctx.func);
            // Const folds leave dead `iconst`s inside the arm
            // chains; `resolve_arm`'s speculation cap counts
            // them and the diamond then looks too wide.
            pliron_cfg::asite!("ifconv2::deadinsts", || {
                jumpthread::remove_dead_insts(&mut p.clctx.func, true)
            });
        }
        if p.dump {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::dump", "==== clif {} after cparm ({k}) ====\n{}",
                    p.fname,
                    p.clctx.func.display()
                )
            };
        }
    }
    // Nested range-check diamonds (`is_ascii_alphabetic` &co) fold
    // leaf-up: `run` rescans to fixpoint internally on one
    // cfg/domtree setup. A diamond needs a `brif` header and `jump`
    // arms — `cparm`'s `const_sweep` folds `brif const` into `jump`,
    // so JUMP can appear here even when entry lacked it. Fresh bits.
    let k = if shape_of(&p.clctx.func) & (shape::CONDBR | shape::JUMP)
        == (shape::CONDBR | shape::JUMP)
    {
        let mut cd = an.take_cd(&p.clctx.func);
        let k = pliron_cfg::asite!("ifconv2::run", || {
            let (c, d) = cd.get_mut(&p.clctx.func);
            ifconv::run_with(
                &mut p.clctx.func,
                p.derived,
                Some((c, d)),
                /* tables */ !p.target.cheap_br_table(),
                /* cascade */ p.simd && p.flags.loopvec,
            )
        });
        if k > 0 {
            cd.stale();
        }
        an.restore_cd(&p.clctx.func, cd);
        k
    } else {
        0
    };
    if k > 0 {
        // Folded merges leave dead forwarders still edging into
        // the merge — remove them so the merge is single-pred,
        // then splice it into the header for a flat single-block
        // loop.
        pliron_cfg::asite!("ifconv2::unreach", || {
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func)
        });
        pliron_cfg::asite!("ifconv2::fusechains", || {
            clifpeep::fusechains(&mut p.clctx.func)
        });
        if p.dump {
            p.dump("ifconv2");
        }
    }
    // Include `cparm`'s mutation count so exact fixed-point gates
    // (`PLIRON_LICM3_GATE`, `PLIRON_LOADFWD3_GATE`, `PLIRON_REPEAT_GATE`)
    // never treat a `cparm`-only mutation as idle.
    cparm_k + k
}

// Unswitch invariant brifs before bcheck: the constant-folded
// copies (e.g. a `capacity == 0` early-out in HashMap::get) shrink
// each version's body and can expose more foldable checks.
fn s_loopversion(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = loopversion::run(
        &mut p.clctx.func,
        an,
        p.noalias,
        p.scoped_na,
        p.nocap,
        p.deref,
        &p.target,
        p.fname,
    );
    note_i128_mint(p, an, k > 0);
    if k > 0 && p.dump {
        p.dump("loopversion");
    }
    k
}

// MEASUREMENT-ONLY probe step (PLIRON_MUTX_FOLD, never ship): fold
// smallvec spill tests in montgomery to constant-true to size the
// control-flow specialization prize. See mutxfold.rs.
fn s_mutxfold(p: &mut Pipe, an: &mut Analysis) -> usize {
    let _ = an;
    let k = mutxfold::run(&mut p.clctx.func, p.fname);
    if k > 0 && p.dump {
        p.dump("mutxfold");
    }
    k
}

fn s_mutxfoldld(p: &mut Pipe, an: &mut Analysis) -> usize {
    let _ = an;
    let k = if pliron_cfg::env_is("PLIRON_MUTX_FOLD", "0") || !pliron_cfg::env_set("PLIRON_MUTX_FOLD") {
        0
    } else if p.fname.contains("montgomery") {
        mutxfold::hoist_probe(&mut p.clctx.func)
    } else {
        0
    };
    if k > 0 && p.dump {
        p.dump("mutxfoldld");
    }
    k
}

fn s_unswitch(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = bcheck::unswitch(&mut p.clctx.func, an, p.fname);
    if k > 0 && p.dump {
        p.dump("unswitch");
    }
    k
}

// bcheck before loopvec: the versioned fast path has no per-iteration
// bounds branches, so it's vectorizable where the checked loop isn't.
fn s_bcheck(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = bcheck::run(&mut p.clctx.func, an, p.fname, p.has_eh);
    note_i128_mint(p, an, k > 0);
    p.dump("bcheck");
    k
}

/// `PLIRON_WASM_DIV64` (default on, `=0` off): on a target with no
/// one-instruction i64 mulhi (wasm32), i64 divisions by constants that
/// `divconst` cannot narrow stay divisions, in `divconst` and in the
/// egraph (`cranelift_codegen::pliron_set_div64_keep`). Read inside each
/// step that depends on it: the step cache keys a step on the env reads
/// made during it, and a read anywhere else let a `=0` build hit
/// entries made with the knob on.
fn set_div64_keep(p: &Pipe) {
    cranelift_codegen::pliron_set_div64_keep(
        !p.target.mulhi64() && pliron_cfg::env_is("PLIRON_WASM_DIV64", "1"),
    );
    // `PLIRON_WASM_DIV32` (wasm only): the same for i32 and narrower
    // divisions by a constant that is not a power of two. wasm has
    // `i32.div_u`/`i32.div_s` (one op, and V8's TurboFan reduces a
    // constant divisor to the multiply itself); the expansion is about
    // ten ops (`docs/history/2026-12-22-wasm-waste.md`).
    cranelift_codegen::pliron_set_div32_keep(
        p.target.is_wasm() && pliron_cfg::env_is("PLIRON_WASM_DIV32", "1"),
    );
}

fn s_divconst(p: &mut Pipe, _an: &mut Analysis) -> usize {
    set_div64_keep(p);
    // Where `umulhi.i64` is a synthesized sequence rather than one
    // `umulh`/`mul` (wasm32), divnarrow's i32 expansion wins.
    let k = divconst::run(&mut p.clctx.func, !p.target.mulhi64());
    if k > 0 && p.dump {
        p.dump("divconst");
    }
    k
}

fn loopvec_wc(p: &Pipe) -> loopvec::WideCaps {
    // Per-function wide-vector probing off the ISA flags: 256-bit lanes
    // under AVX2, 512 under AVX512F — capped by the codegen-wide
    // `wide_vector_bits` ceiling. loopvec drops a loop back to 128
    // whenever its ops lack wide lowerings.
    let isa_flag = |n: &str| {
        p.isa
            .isa_flags()
            .iter()
            .find(|f| f.name == n)
            .map_or(false, |v| v.as_bool().unwrap_or(false))
    };
    let vb = if isa_flag("has_avx512f") {
        512
    } else if isa_flag("has_avx2") {
        256
    } else {
        128
    };
    // Measured on wasm32 SIMD: `PLIRON_VEC_WASM_UNROLL=N` overrides the
    // default vector unroll factor (`UNROLL=4`) on wasm32 where bytecode size
    // is a first-class metric and V8 TurboFan schedules/unrolls hot loops.
    let unroll = if p.target.is_wasm() {
        pliron_cfg::env_get("PLIRON_VEC_WASM_UNROLL")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&u| (1..=4).contains(&u))
            .unwrap_or(0)
    } else {
        0
    };
    let big_unroll2 =
        p.target.is_wasm() && pliron_cfg::env_is("PLIRON_VEC_WASM_BIGU2", "1");
    loopvec::WideCaps {
        vbits: if p.target.is_x64() { vb.min(x64_wide_bits()) } else { 128 },
        fma: isa_flag("has_fma"),
        avx512bw: isa_flag("has_avx512bw"),
        sse2_only: p.target.is_x64() && !isa_flag("has_ssse3"),
        unroll,
        big_unroll2,
    }
}

fn s_loopvec(p: &mut Pipe, an: &mut Analysis) -> usize {
    let wc = loopvec_wc(p);
    let mut k = loopvec::run(
        &mut p.clctx.func,
        an,
        p.fname,
        p.noalias,
        p.tcfg,
        p.simd,
        p.target.is_x64(),
        p.cmp64,
        p.prof,
        wc,
    );
    // `PLIRON_SELKNOWN_VEC_PROBE` (default on since 2026-12-26, `=0` off): on x86-64 (where
    // `SELKNOWN_VEC` is scoped off globally because folding exit `select`s on
    // non-vectorizable loops like lz4 `compress_internal` perturbs
    // `indvars`/`ivrefold`), speculatively fold exit `select`s on a clone and
    // commit ONLY when `loopvec` actually vectorizes a loop. Non-vectorizable
    // loops stay bit-for-bit untouched.
    if p.target.is_x64()
        && p.simd
        && pliron_cfg::env_is("PLIRON_SELKNOWN_VEC_PROBE", "1")
        && pliron_cfg::env_is("PLIRON_SELKNOWN_VEC", "1")
        && !pliron_cfg::env_is("PLIRON_SELKNOWN_VEC_X64", "1")
        && p.clctx.func.dfg.num_blocks() <= 2000
    {
        let prev_tgt = crate::edgeknown::SK_VEC_TGT.with(|c| c.replace(true));
        let hdrs = crate::edgeknown::lane_loop_headers(&p.clctx.func);
        crate::edgeknown::SK_VEC_TGT.with(|c| c.set(prev_tgt));
        if !hdrs.is_empty() {
            let mut cand = p.clctx.func.clone();
            crate::edgeknown::SK_VEC_TGT.with(|c| c.set(true));
            let sk = crate::edgeknown::selects(&mut cand);
            crate::edgeknown::SK_VEC_TGT.with(|c| c.set(prev_tgt));
            if sk > 0 {
                crate::jumpthread::remove_dead_insts(&mut cand, true);
                let cfg = ControlFlowGraph::with_function(&cand);
                crate::jumpthread::remove_dead_webs(&mut cand, &cfg, Some(&hdrs));
                let mut cand_an = Analysis::default();
                if pliron_cfg::pass_enabled("PLIRON_MINTRIP")
                    && crate::mintrip::run(&mut cand, &mut cand_an) > 0
                {
                    cand_an.invalidate(&cand);
                }
                let ck = loopvec::run(
                    &mut cand,
                    &mut cand_an,
                    p.fname,
                    p.noalias,
                    p.tcfg,
                    p.simd,
                    p.target.is_x64(),
                    p.cmp64,
                    p.prof,
                    wc,
                );
                if ck > 0 {
                    p.clctx.func = cand;
                    an.invalidate(&p.clctx.func);
                    k += ck;
                }
            }
        }
    }
    // loopvec emits `base + iv*esize` addressing fresh each iteration;
    // a second indvars round turns them into stepped pointers.
    if k > 0 && p.flags.indvars && config().enabled("PLIRON_INDUCT2") && bisect("indvars2") {
        // loopvec rewrote the loop the cache describes.
        an.invalidate(&p.clctx.func);
        indvars::run(&mut p.clctx.func, an, &p.target, p.derived);
    }
    k
}

fn s_slp(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = slp::run_with_fpromote(
        &mut p.clctx.func,
        an,
        p.noalias,
        p.simd,
        p.target.is_x64(),
        p.cmp64,
        p.target.is_aarch64(),
    );
    p.dump("slp");
    k
}

/// Post-`mergechain` store-seeded SLP pass: unrolled straight-line array ops
/// (such as `u16x16` / `[T; 16]` pipelines) only land in a single block with
/// forwarded constants after `loadfwd2` + `mergechain`. When SLP packs any
/// stores here, immediately run `loadfwd` + `dse` so temporary stack copies
/// disappear before `egraph2`.
fn s_slp2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = slp::run_stores_with_fpromote(
        &mut p.clctx.func,
        an,
        p.noalias,
        p.simd,
        p.target.is_x64(),
        p.target.is_aarch64(),
    );
    if k > 0 {
        p.dump("slp2");
        an.invalidate(&p.clctx.func);
        let f = s_loadfwd2(p, an);
        if f > 0 {
            an.invalidate(&p.clctx.func);
        }
        let d = s_dse2(p, an);
        if d > 0 {
            an.invalidate(&p.clctx.func);
        }
    }
    k
}

fn s_switchmap(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = switchmap::run(&mut p.clctx.func);
    // The new bounds tests are often implied by a dominating check.
    let f =
        if k > 0 && config().enabled("PLIRON_DOMCOND") && config().enabled("PLIRON_SWITCHMAP_FOLD")
        {
            // switchmap::run rewrote edges since the last bump — refresh
            // the shared epoch rather than building a private cfg/dt.
            an.invalidate(&p.clctx.func);
            let (cfg, dt) = an.cfg_dt(&p.clctx.func);
            let folds = jumpthread::fold_dominated_conds_at(&mut p.clctx.func, cfg, dt);
            p.stats.dominated_folds += folds;
            if folds > 0 {
                jumpthread::fold_const_branches(&mut p.clctx.func)
            } else {
                0
            }
        } else {
            0
        };
    if k > 0
        && crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::switchmap", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::switchmap", "switchmap {k} fold {f} {}", p.fname)
        };
    }
    0
}

fn s_constbr2(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = jumpthread::fold_const_branches(&mut p.clctx.func);
    if k > 0
        && crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::constbr", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::constbr", "constbr {k} {}", p.fname)
        };
    }
    k
}

/// `PLIRON_WASM_SMALLFN=<insts>` (default 120, `=0` off, wasm): a
/// function of at most that many instructions when a loop-duplicating
/// step comes up skips the step (`looprot`, `looprot2`, `punroll` with its
/// peeling). V8 inlines a
/// wasm callee only up to 500 body bytes (`--wasm-inlining-max-size`);
/// LLVM's `memchr_aligned` is 294 bytes and its `memcmp` 74, so V8 inlines
/// both into the string searches of the dsa `dims_page` row, while ours
/// were 1,329 and 602 bytes (eight peeled copies of each byte loop plus
/// the rotated guards) and stayed calls: `memchr_aligned` alone was 395 ms
/// of self time against LLVM's 4 there. Without the three steps they are
/// 340 and 116 bytes. Only when every loop is a search loop (two or more
/// exit edges: a match or mismatch besides the bound): a small function
/// with a plain counted loop (wasm `k_iterw`'s filtered sum, 4M trips per
/// call) wants the rotated, unrolled loop and is not a hot callee.
fn wasm_small_fn(p: &Pipe, an: &mut Analysis) -> bool {
    if !wasm_small_size(p) {
        return false;
    }
    let f = &p.clctx.func;
    let a = an.cfg_dt_la(f);
    let mut exits: FxHashMap<cranelift_codegen::loop_analysis::Loop, usize> = FxHashMap::default();
    for b in f.layout.blocks() {
        let Some(lp) = a.la.innermost_loop(b) else { continue };
        let e = exits.entry(lp).or_default();
        for s in a.cfg.succ_iter(b) {
            if !a.la.is_in_loop(s, lp) {
                *e += 1;
            }
        }
    }
    !exits.is_empty() && exits.values().all(|&n| n >= 2)
}

fn wasm_small_size(p: &Pipe) -> bool {
    static N: pliron_cfg::EnvMemo<usize> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_WASM_SMALLFN").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    if *N == 0 || !p.target.is_wasm() {
        return false;
    }
    let f = &p.clctx.func;
    let mut n = 0usize;
    for b in f.layout.blocks() {
        n += f.layout.block_insts(b).count();
        if n > *N {
            return false;
        }
    }
    true
}

fn s_punroll(p: &mut Pipe, an: &mut Analysis) -> usize {
    if wasm_small_fn(p, an) {
        return 0;
    }
    // The wasm-only rules in punroll are measurement boundaries.
    punroll::set_target_x64(p.target.is_x64());
    let k = punroll::run(&mut p.clctx.func, an, p.fname, p.prof, p.target.is_wasm());
    if k > 0 && p.dump {
        p.dump("punroll");
    }
    k
}

fn s_punroll_rot(p: &mut Pipe, an: &mut Analysis) -> usize {
    if wasm_small_fn(p, an) {
        return 0;
    }
    punroll::set_target_x64(p.target.is_x64());
    let k = punroll::run_rot(&mut p.clctx.func, an, p.fname, p.prof, p.target.is_wasm());
    if k > 0 && p.dump {
        p.dump("punroll_rot");
    }
    k
}

fn s_constdedup(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (_, dt) = an.cfg_dt(&p.clctx.func);
    let k = constdedup::run(&mut p.clctx.func, dt);
    p.dump("constdedup");
    k
}

fn s_constsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    let uses = an.uses(&p.clctx.func);
    let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(&p.clctx.func);
    let k = constsink::run(&mut p.clctx.func, cfg, dt, la, &uses, p.target.is_aarch64());
    p.dump("constsink");
    k
}

fn s_splink(p: &mut Pipe, an: &mut Analysis) -> usize {
    let CfgDtLa { la, .. } = an.cfg_dt_la(&p.clctx.func);
    let k = splink::run(&mut p.clctx.func, la, p.target.is_x64());
    p.dump("splink");
    k
}

fn s_frozen_loads(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if p.frozen.is_empty() {
        return 0;
    }
    let k = clifpeep::frozen_loads(&mut p.clctx.func, p.frozen);
    if p.dump {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::dump", "==== clif {}: {k} frozen loads, params {:?} ====\n{}",
                p.fname,
                p.frozen,
                p.clctx.func.display()
            )
        };
    }
    k
}

// `isub x, k` → `iadd x, -k` so x64's `lea` lowering can write a
// call-arg/phi result non-destructively instead of `mov` + `sub`.
fn s_sublea(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `ovkill` is the only `cfg` consumer; don't materialize it when off.
    let cfg = crate::pass_enabled("PLIRON_OVKILL").then(|| an.cfg(&p.clctx.func));
    clifpeep::sublea(&mut p.clctx.func, cfg)
}

// Constant folding for insts the loop passes emit after `clifpeep`'s
// early round — see the `csweep2` step.
fn s_csweep2(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::const_sweep(&mut p.clctx.func)
}

// `sublea`'s `ovkill` runs before the niche selects collapse to params
// (sameargs3/webmerge): one more bound-decided `icmp x, k` pass after
// them — see the `ovkill2` step.
fn s_ovkill2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let cfg = an.cfg(&p.clctx.func);
    let k = clifpeep::ovkill(&mut p.clctx.func, cfg);
    if k > 0 {
        // A bound-decided check often leaves `brif` on a constant
        // (`Chars::next`'s dead None arm). Fold those edges now when one is
        // on a loop back edge: looprot2 otherwise sees the dead exit arms as
        // extra predecessors and refuses the multi-latch scan-loop rotation.
        // Leave unrelated constant branches for the usual threading cleanup;
        // folding them here perturbs edgehoist's late block shapes.
        let exposes_rot = !pliron_cfg::env_is("PLIRON_OVKILL2_FOLD", "0") && {
            let (_, dt) = an.cfg_dt(&p.clctx.func);
            p.clctx.func.layout.blocks().any(|b| {
                let Some(t) = p.clctx.func.layout.last_inst(b) else {
                    return false;
                };
                let InstructionData::Brif { arg, blocks, .. } = p.clctx.func.dfg.insts[t] else {
                    return false;
                };
                let k = p.clctx.func.dfg.value_def(p.clctx.func.dfg.resolve_aliases(arg)).inst().is_some_and(|d| {
                    matches!(p.clctx.func.dfg.insts[d], InstructionData::UnaryImm { opcode: Opcode::Iconst, .. })
                });
                k && blocks.iter().any(|c| {
                    dt.block_dominates(c.block(&p.clctx.func.dfg.value_lists), b)
                })
            })
        };
        if exposes_rot && jumpthread::fold_const_branches(&mut p.clctx.func) > 0 {
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            jumpthread::remove_dead_insts(&mut p.clctx.func, true);
            an.invalidate(&p.clctx.func);
        }
        p.dump("ovkill2");
    }
    k
}

// `brif (icmp x <u 0x80)` / `brif (icmp x <s 0)` sign-bit tests →
// `brif (band v, 1<<b)` — see `clifpeep::sgntest`.
// Skipped on wasm: `i32.const k; i32.and; i32.const 0; i32.ne; br_if` is
// larger than `i32.const k; i32.lt_u; br_if` (-86 B on wasmbench, geomean flat
// 0.930x under `--perturb=8`).
fn s_sgntest(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if p.target.is_wasm() {
        return 0;
    }
    clifpeep::sgntest(&mut p.clctx.func)
}

// `uload8` -> `sload8` under byte-transparent uses, and byte-mask
// equality tests on sign-extended bytes -> one compare — see
// `clifpeep::sextload`.
fn s_sextload(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::sextload(&mut p.clctx.func);
    if k > 0 {
        p.dump("sextload");
    }
    k
}

// Two-compare range predicates (`x >= lo && x <= hi`) merged to
// `(x - lo) <u w` — see `clifpeep::rgmerge`.
fn s_rgmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::rgmerge(&mut p.clctx.func);
    if k > 0 {
        p.dump("rgmerge");
    }
    k
}

// Complementary `load (select)` pairs → two speculative loads + value
// selects. The diamonds only collapse into selects late (fuse/
// sameargs), so this runs near the end rather than in `clifpeep`'s
// early round (which also runs it for anything already selected).
fn s_loadsel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::loadsel(&mut p.clctx.func)
}

// `op multi_use, one_use` → `op one_use, multi_use` on commutative
// binops: the fewer-use operand takes two-address dst, so regalloc
// clobbers it in place instead of copying the live one (`movdqa`
// splat copies in matmul's `mulpd` loop).
fn s_commute(p: &mut Pipe, _an: &mut Analysis) -> usize {
    commute::run(&mut p.clctx.func)
}

// Scalar min/max wider than a register (i128) has no Cranelift
// lowering on any target; several passes can emit it.
fn s_wide_minmax(p: &mut Pipe, _an: &mut Analysis) -> usize {
    clifpeep::wide_minmax(&mut p.clctx.func)
}

// Rebind cold-call args defined in hot code so their ABI register
// pinning lands at the cold call site instead of constraining the
// whole hot loop's register allocation.
fn s_coldarg(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // Nothing pins registers without our allocator (wasm); the disguised
    // `umulhi x, 0` zero would only cost a widened-mul expansion per
    // cold arg.
    let k = if !p.target.has_regalloc() {
        0
    } else {
        clifpeep::coldargs(&mut p.clctx.func, pliron_cfg::env_is("PLIRON_COLDCOPY", "1"))
    };
    if k > 0 && p.dump {
        p.dump("coldargs");
    }
    k
}

// Splice single-predecessor successors into their predecessor so
// hot loops broken into several blocks by cold-edge branches lose
// the per-edge register-allocation copy shuffle.
fn s_slprec(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `=1` on any target; by default on aarch64 (`PLIRON_SLP_REC_A64`, where
    // it was measured); `PLIRON_SLP_REC=0` off everywhere (the step gate).
    if !(pliron_cfg::env_is("PLIRON_SLP_REC", "1")
        || (p.target.is_aarch64() && pliron_cfg::env_is("PLIRON_SLP_REC_A64", "1")))
    {
        return 0;
    }
    let k = crate::slprec::run(&mut p.clctx.func, an, p.noalias, p.simd);
    if k > 0 && p.dump {
        p.dump("slprec");
    }
    k
}

fn s_recassoc(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Paired with the vendored `PLIRON_A64_UABDL`: alone, the regrouping
    // keeps Paeth's `a - c` for its `iabs` and adds an op.
    if !on_or_a64(p, "PLIRON_RECASSOC", "PLIRON_RECASSOC_A64") {
        return 0;
    }
    let k = crate::recassoc::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("recassoc");
    }
    k
}

fn s_fuse(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::fusechains(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("fuse");
    }
    k
}

// Retarget edges past `jump`-only forwarder blocks, including
// try_call landing-pad and normal-return edges that the earlier
// jumpthread bypass cannot touch; each surviving forwarder emits a
// `b` in the final stream.
fn s_edgefwd(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = edgefwd::run(&mut p.clctx.func, &mut p.renames);
    if k > 0 && p.dump {
        p.dump("edgefwd");
    }
    k
}

// Fold multi-pred forwarders edgefwd leaves: `brif`-only blocks
// absorbed into `jump` preds, and `jump` forwarders with
// escaping params. Must run before coldedges so any hot->cold
// edges it creates still get cold adapters.
fn s_foldf(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::foldforwarders(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("foldf");
    }
    k
}

// Fold compares decided by dominating branch conditions (bounds
// checks implied by earlier checks) before the cold-edge split:
// a folded check's dead panic edge then never gets an adapter.
fn s_celim(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = celim::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("celim");
    }
    k
}

// Conditional push-in: `brif (icmp eq x, k)` proves `x == k` inside the
// taken arm — rewrite in-arm operands to `k` and clone the pure
// predecessor insts they specialize into the arm head, where the
// constant sweeps fold them (eggcc's push-in for `bop(const, x)`
// if-inputs). Runs before celim so arm-local specialization folds
// before condition folding rewrites the arm conditions.
fn s_pushin(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = pushin::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("pushin");
    }
    k
}

// Reassociate `((r + a) + b) + c` accumulator chains into `r + ((a +
// b) + c)` when `r` is a block param — one add stays on the
// loop-carried edge instead of the whole chain (LLVM's isel shape).
fn s_reassoc(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = reassoc::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("reassoc");
    }
    k
}

fn s_rebase(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = rebase::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("rebase");
    }
    k
}

fn s_memrebase(p: &mut Pipe, an: &mut Analysis) -> usize {
    // The equality-test rewrite is sub-gated: exact counts in
    // rust-compression are a wash (decompress and the Huffman tree
    // builder gain a little, the zopfli hash walk loses more —
    // `target/au-report.md`), so it stays measurement infrastructure
    // until the counted-loop shapes it needs actually fire.
    let cmp = std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_MEMREBASE_CMP", "1"));
    let k = rebase::run_mem_opts(&mut p.clctx.func, an, p.target, *cmp);
    if k > 0 && p.dump {
        p.dump("memrebase");
    }
    k
}

// Recurrence-copy elimination by same-block reordering — see
// `rebase::run_stepsink`.
fn s_stepsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    let no_nocap = FxHashMap::default();
    let k = rebase::run_stepsink(
        &mut p.clctx.func,
        an,
        p.target,
        p.noalias,
        p.scoped_na,
        p.deref,
        if pliron_cfg::env_is("PLIRON_STEPSINK_NCC", "1") { p.nocap } else { &no_nocap },
    );
    if k > 0 && p.dump {
        p.dump("stepsink");
    }
    k
}

// Edges into a block that only re-tests a condition the edge decides —
// see `brthread`.
fn s_brthread(p: &mut Pipe, an: &mut Analysis) -> usize {
    let max_rounds = if pliron_cfg::env_is("PLIRON_BRTHREAD_PARAM", "1") {
        2
    } else {
        1
    };
    let mut total = 0;
    for _ in 0..max_rounds {
        let (cfg, dt) = an.cfg_dt(&p.clctx.func);
        let k = crate::brthread::run(&mut p.clctx.func, cfg, dt);
        if k == 0 {
            break;
        }
        total += k;
        an.invalidate(&p.clctx.func);
    }
    if total > 0 && p.dump {
        p.dump("brthread");
    }
    total
}

// `PLIRON_VEC_NNTHREAD` (opt-in), right ahead of loopvec: a bare `brif`
// re-testing what its predecessor decided goes (`brthread`), and a lane
// loop's header params nothing reads (an `array::IntoIter` element the
// unrolled inner loop passed around, now unused) are dropped: loopvec takes
// every header param for a lane or an accumulator.
fn s_vecprep(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Only run where vectorization exists: on scalar wasm32 (no `+simd128`),
    // `brthread` restructures `tokenize::run`'s hot UTF-8 loop (+18 ops,
    // +14% runtime) with no loopvec payoff.
    if !p.simd {
        return 0;
    }
    let mut k = if an.shape_bits(&p.clctx.func) & shape::CONDBR != 0 { s_brthread(p, an) } else { 0 };
    let (hdrs, lblocks) = crate::edgeknown::lane_typed_headers(&p.clctx.func);
    if !lblocks.is_empty() {
        // A slot round trip of a loop-invariant value (image's coefficient
        // pair stored as one `i64`, read as two `f32`s) is an `addr` bail.
        let le = p.target.is_aarch64() || p.target.is_x64() || p.target.is_wasm();
        let n = crate::slotpun::run(&mut p.clctx.func, &lblocks, le);
        if n > 0 {
            crate::jumpthread::remove_dead_insts(&mut p.clctx.func, true);
            an.invalidate(&p.clctx.func);
            k += n;
        }
    }
    if !hdrs.is_empty() {
        let cfg = ControlFlowGraph::with_function(&p.clctx.func);
        let n = crate::jumpthread::remove_dead_webs(&mut p.clctx.func, &cfg, Some(&hdrs));
        if n > 0 {
            crate::jumpthread::remove_dead_insts(&mut p.clctx.func, true);
            an.invalidate(&p.clctx.func);
            k += n;
        }
    }
    if k > 0 && p.dump {
        p.dump("vecprep");
    }
    k
}

// Edges through a small merge every incoming edge decides with a constant,
// stores included — see `mergethread`.
fn s_mergethread(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::mergethread::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("mergethread");
        }
    }
    k
}

// The late `mergethread` round: thread, fold what the copies made constant
// (their compares and the arithmetic feeding the next merge's edges), fold
// branches, and go again while something threads.
fn s_mergethread2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut total = 0;
    for _ in 0..4 {
        let k = crate::mergethread::run_with(&mut p.clctx.func, true);
        if k == 0 {
            break;
        }
        total += k;
        let func = &mut p.clctx.func;
        // A successor no edge picked is unreachable, with uses of the
        // removed merge's values in it.
        jumpthread::remove_unreachable_blocks(func);
        let env = jumpthread::known_values(func);
        let mut folds: Vec<(Inst, i64)> = Vec::new();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                let rs = func.dfg.inst_results(i);
                if rs.len() != 1 || func.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::Iconst {
                    continue;
                }
                let ty = func.dfg.value_type(rs[0]);
                if !ty.is_int() || ty.bits() > 64 {
                    continue;
                }
                if let Some(&c) = env.get(&rs[0]) {
                    folds.push((i, c as i64));
                }
            }
        }
        for (i, c) in folds {
            let ty = func.dfg.value_type(func.dfg.first_result(i));
            cranelift_codegen::ir::InstBuilder::iconst(func.replace(i), ty, c);
        }
        if jumpthread::fold_const_branches(func) > 0 {
            jumpthread::remove_unreachable_blocks(func);
            jumpthread::merge_chains(func, &mut jumpthread::Cd::new());
        }
        jumpthread::remove_dead_insts(func, true);
    }
    if total > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("mergethread2");
        }
        // Shift amounts the folds made constant (`x << 64` on `i128`).
        if crate::pass_enabled("PLIRON_WIDE128") {
            s_wide128(p, an);
        }
    }
    total
}

// `base + i * stride` onto a pointer IV — see `ivsr`.
fn s_ivsr(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::ivsr::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("ivsr");
    }
    k
}

fn s_addrdist(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Default-on on x86-64 only (where `[base + disp32]` folds arbitrary i32
    // displacements and `fft_f64` was measured: -9.79% insns / -4.9% cycles;
    // `slotpromlt` regressed 1471 -> 1472 B on aarch64). `PLIRON_ADDRDIST=1`
    // forces other targets; `PLIRON_ADDRDIST=0` turns it off everywhere.
    if !p.target.is_x64() && !pliron_cfg::env_is("PLIRON_ADDRDIST", "1") {
        return 0;
    }
    let mut k = crate::clifpeep::addrdist(&mut p.clctx.func, &p.target);
    if k > 0 {
        an.invalidate(&p.clctx.func);
    }
    if pliron_cfg::env_is("PLIRON_ADDRDIST_INV", "1") {
        let k2 = crate::clifpeep::addrdist_inv(&mut p.clctx.func, an, &p.target);
        if k2 > 0 {
            an.invalidate(&p.clctx.func);
            k += k2;
        }
    }
    if k > 0 && p.dump {
        p.dump("addrdist");
    }
    k
}

fn s_lsr(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = lsr::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("lsr");
    }
    k
}

// `(a ⊕ deep) ⊕ shallow` -> `(a ⊕ shallow) ⊕ deep` inside a block, so
// the most recently computed operand waits for one op (blake3's G).
fn s_hreassoc(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = hreassoc::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("hreassoc");
    }
    k
}

// Refold loop-carried affine params (i' = i+s on every back
// edge) onto one anchor IV: `p` becomes `bp + r*i` computed in
// the loop body instead of a regalloc parallel copy plus an
// increment on the back edge. Runs after celim (icmp folds can
// change which param is the counter) and before sameargs so
// newly-uniform params are still picked up.
//
// Load/store uses of dropped params get a fresh `bp + scaled(iv)`
// per use that folds into a base+index*scale amode, so no
// address math materializes; constant-trip counters fold their
// exit test onto the anchor's step value and die with deadrecs.
fn s_tripfold(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = tripfold::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("tripfold");
    }
    k
}

fn s_ivrefold(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (k, pmap) = ivrefold::run(&mut p.clctx.func, an, p.target.amode_scale());
    if !pmap.is_empty() {
        carry_pmap(p, &pmap);
    }
    if k > 0 && p.dump {
        p.dump("ivrefold");
    }
    k
}

// Drop loop params whose only uses feed their own back-edge
// arg — dead recurrences (e.g. the i*4 byte-offset cursor
// indvars leaves when addressing moved to another param).
// Forward liveness can't see these: the param is "used" by
// its increment and the increment is "used" by the edge.
fn s_deadrec(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = ivrefold::deadrecs(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("deadrec");
    }
    k
}

// Per-block CSE of duplicate pure insts so redundant chains
// (the vectorizer's separate load/store address streams,
// rustc's repeated index math) collapse to one value before
// sameargs merges the now-identical edge args.
fn s_rangefold0(p: &mut Pipe, _an: &mut Analysis) -> usize {
    rangefold::run_early(&mut p.clctx.func)
}

fn s_rangefold(p: &mut Pipe, _an: &mut Analysis) -> usize {
    rangefold::run(&mut p.clctx.func)
}

// A merge param's pure use-chain sunk onto the incoming edges (the
// inverse of arghoist): `count + flag` where flag merges as 1/0/ret
// becomes per-edge `count+1` / `count+ret0` — the flag's merge slot
// (a spill in regalloc) disappears.
fn s_cmp3(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (_, dom) = an.cfg_dt(&p.clctx.func);
    let k = cmp3::run(&mut p.clctx.func, dom);
    if k > 0 {
        p.dump("cmp3");
    }
    k
}

fn s_paramsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (_, dom) = an.cfg_dt(&p.clctx.func);
    let (k, moved) = paramsink::run(&mut p.clctx.func, dom);
    if !moved.is_empty() {
        let pmap: FxHashMap<Value, Value> = moved.into_iter().collect();
        carry_pmap(p, &pmap);
        rekey_after(p, pmap.values().copied());
    }
    if k > 0 {
        p.dump("paramsink");
    }
    k
}

// `icmp eq (select c, 0, ptr), 0` → `c` when `ptr` is non-null — the
// Option-niche test behind `Chars::next`'s bounds check; kills the
// `mov 0; cmp; csel; cmp` tail sequence.
fn s_niche(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Every `fold_of` candidate is an `icmp` — without one the
    // `NonNull` build and the pass itself can't produce a rewrite. The
    // trailing dead-inst sweep stays unguarded.
    let k = if an.shape_bits(&p.clctx.func) & shape::TESTC != 0 {
        let nn = jumpthread::NonNull::new(
            &p.clctx.func,
            an.cfg_dt(&p.clctx.func).0,
            p.nonnull,
            p.derived,
        );
        niche::run(&mut p.clctx.func, &nn)
    } else {
        0
    } + jumpthread::remove_dead_insts(&mut p.clctx.func, true);
    if k > 0 {
        p.dump("niche");
    }
    k
}

// `PLIRON_NFOLD_EARLY` (step `nfold0`, ahead of `selknown`): the niche
// fold (after `select c, a, (select c, b, d)` became `select c, a, d`),
// and when it fired the split of joins that re-test the condition they
// join on (`jumpthread::split_rejoin_tests`), a dead-instruction sweep and
// jump-chain fusing. `Enumerate<slice::Iter>::next` returns an
// `Option<(usize, &T)>` that the first jumpthread if-converts: the loop
// tests `select(p == end, 0, p) == 0` in a block of its own and passes the
// cursor and counter through `select`s, so `bcheck` sees no counted loop.
// With the test read as `p == end` the split threads the join away and
// the header ends in the exit test, its back edge passing `p + 4` and
// `i + 1` (image's `horizontal_sample` tap loop).
//
// `PLIRON_NFOLD_EARLY=1` on any target; on aarch64 by default
// (`PLIRON_NFOLD_EARLY_A64`, where it was measured); `=0` off everywhere
// (the step gate).
fn s_nfold0(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !(pliron_cfg::env_is("PLIRON_NFOLD_EARLY", "1")
        || (p.target.is_aarch64() && pliron_cfg::env_is("PLIRON_NFOLD_EARLY_A64", "1")))
    {
        return 0;
    }
    if an.shape_bits(&p.clctx.func) & shape::TESTC == 0 {
        return 0;
    }
    let s = jumpthread::fold_same_cond_selects(&mut p.clctx.func);
    if s > 0 {
        an.invalidate(&p.clctx.func);
    }
    let k = {
        let nn = jumpthread::NonNull::new(
            &p.clctx.func,
            an.cfg_dt(&p.clctx.func).0,
            p.nonnull,
            p.derived,
        );
        // Pointer niches only (`select c, 0, p == 0`): the discriminant
        // form (`PLIRON_NICHE_DISCR`, both select arms constant) waits for
        // `vrp`. Folded this early it decided regex's `Utf8Sequences::next`
        // `&start[..n]` checks (`n = select c, 3, 4` against 5) before
        // `jtr` could copy the `encode_utf8` stores per length: +9% there,
        // regex +0.20%, image unchanged.
        niche::run_with_niche_discr(&mut p.clctx.func, &nn, false, false)
    };
    if k == 0 {
        return s;
    }
    an.invalidate(&p.clctx.func);
    // Not a full jumpthread round: it if-converts png's filter loops before
    // `loopvec` sees them (image +75M instructions).
    let mut n = k;
    // `PLIRON_REJOIN_MULTI`: the niche fold leaves the join's re-test in a
    // block of its own (`icmp; brif` behind a `jump`), which the split
    // only takes once the chain is fused.
    if pliron_cfg::env_is("PLIRON_REJOIN_MULTI", "1") {
        n += jumpthread::remove_dead_insts(&mut p.clctx.func, true);
        n += clifpeep::fusechains(&mut p.clctx.func);
    }
    n += jumpthread::split_rejoin_tests(&mut p.clctx.func);
    an.invalidate(&p.clctx.func);
    n += jumpthread::remove_dead_insts(&mut p.clctx.func, true);
    n += clifpeep::fusechains(&mut p.clctx.func);
    p.dump("nfold0");
    n
}

// `PLIRON_NFOLD2`: the plain null tests webmerge exposes (regex's
// `InstPtrs` varint loop tests its byte cursor against null per byte).
fn s_nfold2(p: &mut Pipe, an: &mut Analysis) -> usize {
    if an.shape_bits(&p.clctx.func) & shape::TESTC == 0 {
        return 0;
    }
    let nn = jumpthread::NonNull::new_ext(&p.clctx.func, an.cfg_dt(&p.clctx.func).0, p.nonnull, p.derived, true);
    let k = niche::run_with(&mut p.clctx.func, &nn, true);
    if k > 0 {
        // `PLIRON_NFOLD2_BR` (default on, `=0` off): a test this fold decided leaves
        // `brif` on a constant, and no later step folds branches: hashbrown's
        // `reserve_rehash` ran `mov w1, #0; cbz w1` twice per call.
        if pliron_cfg::env_is("PLIRON_NFOLD2_BR", "1") && jumpthread::fold_const_branches(&mut p.clctx.func) > 0 {
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
            // A folded branch can leave a parameter block that only jumps
            // into its sole successor (a loop header split in two).
            jumpthread::merge_chains(&mut p.clctx.func, &mut jumpthread::Cd::new());
        }
        jumpthread::remove_dead_insts(&mut p.clctx.func, true);
        an.invalidate(&p.clctx.func);
        p.dump("nfold2");
    }
    k
}

// A compare on a join's parameter every incoming edge decides — see
// `joincmp`.
fn s_joincmp(p: &mut Pipe, an: &mut Analysis) -> usize {
    joincmp_step(p, an, false)
}

fn s_joincmp2(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !on_or_a64(p, "PLIRON_JOINCMP_LATE", "PLIRON_JOINCMP_LATE_A64") {
        return 0;
    }
    joincmp_step(p, an, true)
}

fn joincmp_step(p: &mut Pipe, an: &mut Analysis, strict: bool) -> usize {
    let (cfg, dt) = an.cfg_dt(&p.clctx.func);
    let k = crate::joincmp::run_with(&mut p.clctx.func, cfg, dt, strict);
    if k > 0 {
        jumpthread::remove_dead_insts(&mut p.clctx.func, true);
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("joincmp");
        }
    }
    k
}

// `brif c` edge args `select(c,a,b)` collapse to an arm — the loop-tail
// `csel` materializing `select(end?, 0, cursor)` on the edge where
// `end?` is already known-false.
fn s_selargs(p: &mut Pipe, an: &mut Analysis) -> usize {
    // `selargs` only rewrites `brif` edge args — keep the dead-inst
    // sweep unguarded.
    let mut k = if an.shape_bits(&p.clctx.func) & shape::CONDBR != 0 {
        clifpeep::selargs(&mut p.clctx.func)
    } else {
        0
    };
    // `PLIRON_SELARGS_EXT=1`: the arguments selargs picked can decide a
    // compare the destination block makes of them.
    if k > 0 && pliron_cfg::env_is("PLIRON_SELARGS_EXT", "1") {
        let t = clifpeep::edge_selfcmp(&mut p.clctx.func);
        if t > 0 {
            jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        }
        k += t;
    }
    k += jumpthread::remove_dead_insts(&mut p.clctx.func, true);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("selargs");
    }
    k
}

fn s_lcse(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::lcse_facts_target(&mut p.clctx.func, p.vfacts, p.target);
    if k > 0 && p.dump {
        p.dump("lcse");
    }
    k
}

// Dominator-scoped value numbering. lcse is per-block, so the
// duplicated increments looprot/punroll leave on sibling diamond
// edges (`i+1` recomputed per arm, then passed as merge params)
// never unify. dgvn aliases the dominated copies to the
// dominating def; sameargs then drops the now-uniform params and
// the increment materializes once above the branch.
fn s_dgvn(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (_, dt) = an.cfg_dt(&p.clctx.func);
    let k = clifpeep::dgvn(&mut p.clctx.func, dt);
    if k > 0 && p.dump {
        p.dump("dgvn");
    }
    k
}

// Drop block params that receive the same value on every
// incoming edge (and merge duplicate params): each surviving
// param costs a regalloc parallel copy per conditional pred —
// the `mov;b` edge-split blocks that dominate the block count.
// Runs before coldedges so adapters inherit smaller arg lists.
fn s_sameargs(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::sameargs", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::sameargs", "--- sameargs {}", p.fname)
        };
    }
    let (k, pmap) = clifpeep::sameargs(&mut p.clctx.func);
    if k > 0 {
        carry_pmap(p, &pmap);
        rekey_after(p, pmap.values().copied());
        if p.dump {
            p.dump("sameargs");
        }
    }
    k
}

// `brif (icmp cc (select c, K, x), K)` niche-select dispatch →
// `brif c` + a middle block testing `x` — see
// `jumpthread::split_niche_tests`.
fn s_seltest(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = jumpthread::split_niche_tests(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("seltest");
    }
    k
}

// Second load-forwarding pass. sameargs' param drops (esp. affparm's
// `p_j = p_i + k` collapse) turn formerly opaque param addresses into
// `iadd` chains that `concrete` peels to exact (root, offset) locs —
// making stores/loads that were unprovable at the early run disjoint.
/// `PLIRON_VEC_LOADFWD` (vector/scalar forwarding through 128-bit
/// stores) was measured on wasm32, where it removed stack round trips
/// (`docs/history/2026-12-20-wasm-simd-loadfwd.md`). On x86-64 it costs:
/// tiny-skia's lowp stages (`[u16; 16]` lanes) ran 1.240x LLVM's
/// instructions with it and 0.867x without, the 8-app geomean 1.040x ->
/// 0.993x, `.text` -56.5 KB (`docs/history/2026-12-21-x64-rerating.md`).
/// aarch64 measured mixed within 0.7% and keeps it.
/// `PLIRON_VEC_LOADFWD_X64=1` turns it on for x86-64.
fn vec_loadfwd_target(p: &Pipe) -> bool {
    !p.target.is_x64() || pliron_cfg::env_is("PLIRON_VEC_LOADFWD_X64", "1")
}

fn s_cmpreconst(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::edgeknown::reconst_cmp_params(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("cmpreconst");
        }
    }
    k
}

fn s_loadfwd2(p: &mut Pipe, an: &mut Analysis) -> usize {
    loadfwd::LF_VEC.with(|c| c.set(vec_loadfwd_target(p)));
    loadfwd::LF_X64.with(|c| c.set(p.target.is_x64()));
    let breg_now = live_block_region(p);
    let uses = an.uses_cached(&p.clctx.func);
    let (cfg, pf, ps) = an.lf_inputs(&p.clctx.func);
    // After `slotmerge` reuses a physical `StackSlot` for distinct-lifetime
    // locals, pre-merge `!invariant.load` and `operand_frozen` facts can
    // alias a merged slot (including through `select`/block-param pointers),
    // falsely sheltering writes to the reused slot (self-host `cmp3::Sets::build`
    // via `s_vecslotfwd`). Drop both when running post-`slotmerge`.
    let empty_inv = FxHashSet::default();
    let empty_ofz = FxHashMap::default();
    let (invariant, operand_frozen) = if p.slots_merged {
        (&empty_inv, &empty_ofz)
    } else {
        (p.invariant, &*p.operand_frozen)
    };
    let k = loadfwd::run_deref(
        &mut p.clctx.func,
        cfg,
        pf,
        ps,
        p.noalias,
        p.scoped_na,
        invariant,
        operand_frozen,
        &breg_now,
        p.region_parent,
        p.nowrite,
        p.call_frozen,
        p.nocap,
        p.wclean,
        p.deref,
        uses,
    );
    if k > 0 && p.dump {
        p.dump("loadfwd2");
    }
    k
}

/// Post-`egraph2` load forwarding (`PLIRON_LOADFWD3`): forwards duplicate
/// loads exposed once `egraph2` GVN-merges addresses. Under
/// `PLIRON_LOADFWD3_NOPRE=1` (opt-in), disables the redundant 3rd `LOADPRE`
/// hoisting pass so post-`egraph2` forwarding keeps duplicate-load wins
/// without hoisting loads across blocks/loops (which breaks x86-64 RMW
/// `inc [mem]` in `csv::Writer::delimiter` and raises spills).
fn s_loadfwd3(p: &mut Pipe, an: &mut Analysis) -> usize {
    static GATE: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADFWD3_GATE", "1"));
    static EFF_GATE: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_EFFECT_GATE", "1"));
    static EFF_CHECK: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_EFFECT_CHECK", "1"));
    let dirty = an.dirty_lf2.take();
    let dirty_steps = if *EFF_CHECK {
        std::mem::take(&mut an.dirty_lf2_steps)
    } else {
        Vec::new()
    };
    let idle_ver = an.lf2_idle.take() == Some(an.change_ver);
    let can_skip_eff = dirty.is_some_and(|d| d & effect::LF_RELEVANT == 0);
    if !*EFF_CHECK {
        if *GATE && idle_ver {
            p.log("loadfwd3-skip-idle", 1);
            return 0;
        }
        if *EFF_GATE && can_skip_eff {
            p.log("loadfwd3-skip-eff", 1);
            return 0;
        }
    }
    p.log("loadfwd3-ran", 1);
    let s0 = (*EFF_CHECK && can_skip_eff).then(|| {
        let f = &p.clctx.func;
        (f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks())
    });
    let k = if pliron_cfg::env_is("PLIRON_LOADFWD3_NOPRE", "1") {
        loadfwd::without_pre(|| s_loadfwd2(p, an))
    } else {
        s_loadfwd2(p, an)
    };
    if let Some(s0) = s0 {
        let f = &p.clctx.func;
        let s1 = (f.dfg.num_insts(), f.dfg.num_values(), f.dfg.num_blocks());
        assert!(
            k == 0 && s1 == s0,
            "PLIRON_EFFECT_CHECK violation on {}: loadfwd3 fired (k={k}, s0={s0:?}, s1={s1:?}) after dirty={dirty:#x?} steps={dirty_steps:?}",
            p.fname,
        );
        p.log("loadfwd3-checked-ok", 1);
    }
    k
}

/// Does `func` store a vector into an explicit stack slot and later load
/// a vector from the same slot? This is the memory round-trip LLVM's
/// memcpyopt removes in the NEON memchr fast paths: the early loadfwd
/// rounds run while the scan's dispatch shape still hides the dominating
/// store, so one narrow late rerun is worthwhile only for functions with
/// this exact shape. The scan is deliberately syntactic — it is a cheap
/// admission test for `loadfwd`, not the transform itself.
fn vecslot_roundtrip(func: &Function) -> bool {
    let mut stored = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::Store { args, .. } => {
                    if !func.dfg.value_type(func.dfg.resolve_aliases(args[0])).is_vector() {
                        continue;
                    }
                    if let ValueDef::Result(di, _) = func.dfg.value_def(args[1])
                        && let InstructionData::StackAddr { opcode: Opcode::StackAddr, stack_slot, .. } = func.dfg.insts[di]
                    {
                        stored.insert(stack_slot);
                    }
                }
                _ => {}
            }
        }
    }
    if stored.is_empty() {
        return false;
    }
    func.layout.blocks().flat_map(|b| func.layout.block_insts(b)).any(|i| {
        if let InstructionData::Load { arg, .. } = func.dfg.insts[i]
            && func.dfg.value_type(func.dfg.first_result(i)).is_vector()
            && let ValueDef::Result(di, _) = func.dfg.value_def(arg)
            && let InstructionData::StackAddr { opcode: Opcode::StackAddr, stack_slot, .. } = func.dfg.insts[di]
        {
            stored.contains(&stack_slot)
        } else {
            false
        }
    })
}

/// Late load forwarding admission-gated to vector stack-slot round-trips
/// (`PLIRON_VECSLOTFWD=1`): serde_json's NEON memchr path materializes
/// the two byte splats through a 48-byte slot in a cold arm. Once the
/// late threading has simplified that arm, `loadfwd` forwards the splats
/// and the fixed frame for the whole `skip_to_escape` function disappears
/// — two stack-pointer instructions on every hot scalar call. A general
/// late loadfwd round is a measured regression (regex), so this reruns it
/// only where the vector-slot shape exists.
fn s_vecslotfwd(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !vecslot_roundtrip(&p.clctx.func) {
        return 0;
    }
    let mut k = s_loadfwd2(p, an);
    if k > 0 && p.dump {
        p.dump("vecslotfwd");
    }
    if k > 0 && pliron_cfg::env_is("PLIRON_VECSLOTFWD_DSE", "1") {
        // Forwarding unrolled vector round-trips after `unroll3` leaves
        // the defining slot stores dead (e.g. `MixedRadix8xnAvx`).
        an.invalidate(&p.clctx.func);
        k += s_dse3(p, an);
    }
    k
}

// `PLIRON_SCOPED_NOALIAS=1`: `loadfwd` on the function as lowered, while
// the inlined callees' `&mut` params are still their clones' entry params
// (`loadfwd::scoped_any`). Functions without a candidate skip it.
// `PLIRON_SCOPEDFWD=0` skips the step (the facts then never apply).
// A probe run first asks whether the fact shelters any loc from a store or
// call in this function; where it does not, the function is left for the
// regular `loadfwd` step (`PLIRON_SCOPEDFWD_PROBE=0`: run regardless).
fn s_scopedfwd(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !loadfwd::scoped_any() || pliron_cfg::env_is("PLIRON_SCOPEDFWD", "0") {
        return 0;
    }
    loadfwd::scoped_prerun(|| {
        if !pliron_cfg::env_is("PLIRON_SCOPEDFWD_PROBE", "0") && loadfwd::scoped_probe(|| s_loadfwd2(p, an)) == 0 {
            return 0;
        }
        s_loadfwd2(p, an)
    })
}

// `band v, 1` on an already-0/1 scalar (rustc's i1 normalization
// residue around `icmp`/`uextend`/`select` booleans) — one `and`
// per element in scalar count_if loops. After sameargs: the merged
// predicate param is only alias-visible once it has dropped.
fn s_mask01(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut k = clifpeep::mask01(&mut p.clctx.func);
    if pliron_cfg::env_is("PLIRON_MASK01_NICHE", "1") {
        let mut cd = an.take_cd(&p.clctx.func);
        k += clifpeep::mask01_niche(&mut p.clctx.func, &mut cd);
        an.restore_cd(&p.clctx.func, cd);
    }
    if k > 0 && p.dump {
        p.dump("mask01");
    }
    k
}

// Thread edges through `brif` dispatch blocks decided by the supplied
// args (Option/enum sentinel selects, constant discriminants): the
// `select`/`ireduce`/`icmp eq k` cascades collapse to a `brif` on the
// flag or a direct edge. Runs before coldedges so any hot->cold edge
// it creates still gets an adapter.
fn s_edgespec(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Adopt the shared cache's cfg/dt storage: refreshes inside
    // edgespec then reuse it rather than allocating afresh.
    let mut cd = an.take_cd(&p.clctx.func);
    let k = edgespec::run(&mut p.clctx.func, &mut cd);
    an.restore_cd(&p.clctx.func, cd);
    if k > 0 && p.dump {
        p.dump("edgespec");
    }
    k
}

fn s_latchspec(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::latchspec::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("latchspec");
    }
    k
}

fn s_invparam(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::invparam::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("invparam");
    }
    k
}

fn s_dupweb(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::dupweb::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("dupweb");
    }
    k
}

fn s_edgesel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = edgesel::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("edgesel");
    }
    k
}

fn s_stubhoist(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = stubhoist::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("stubhoist");
    }
    k
}

/// `brif c, A, B` whose arms are the same `return` — the emulated-EH
/// `eh_check` shape — collapses to `jump`. Runs on every CONDBR function
/// (the `mergechain` step's MULTI gate skips single-brif shims).
fn s_commonret(p: &mut Pipe, _an: &mut Analysis) -> usize {
    use cranelift_codegen::ir::Opcode;
    let f = &mut p.clctx.func;
    let mut n = 0;
    let brifs: Vec<Inst> = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Brif)
        .collect();
    for i in brifs {
        if clifpeep::brif_commondest(f, i) {
            n += 1;
        }
    }
    if n > 0 {
        n += jumpthread::remove_unreachable_blocks(f);
        if p.dump {
            p.dump("commonret");
        }
    }
    n
}

fn s_brbits(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::brbits::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("brbits");
        }
    }
    k
}

fn s_switchadapt(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::switchadapt::run_with(&mut p.clctx.func, p.target.cheap_br_table());
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("switchadapt");
        }
    }
    k
}

fn s_eqtree(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut k = crate::eqtree::run_with_target(&mut p.clctx.func, &p.target);
    if k > 0 {
        if crate::pass_enabled("PLIRON_EQTREE_SWITCHMAP") {
            let sm = crate::switchmap::run(&mut p.clctx.func);
            if sm > 0 {
                k += sm;
                if p.dump {
                    p.dump("eqtree_switchmap");
                }
            }
        }
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("eqtree");
        }
    }
    k
}

fn s_guardsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::guardsink::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("guardsink");
        }
    }
    k
}

fn s_loadsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    if an.shape_bits(&p.clctx.func) & shape::LOAD == 0 {
        return 0;
    }
    let k = crate::guardsink::run_loads(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("loadsink");
        }
    }
    k
}

fn s_loadsink_ret(p: &mut Pipe, an: &mut Analysis) -> usize {
    if an.shape_bits(&p.clctx.func) & shape::LOAD == 0 {
        return 0;
    }
    let k = crate::guardsink::run_loads_ret(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("loadsink_ret");
        }
    }
    k
}

fn s_maskbic(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::maskbic::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("maskbic");
        }
    }
    k
}

fn s_shareuext(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::shareuext::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("shareuext");
        }
    }
    k
}

fn s_coldstore(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::guardsink::cold_stores(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("coldstore");
        }
    }
    k
}

fn s_edgesink(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // `PLIRON_EDGESINK_NOBACK=1` any target, `_A64` aarch64, `=0` off.
    let noback = !pliron_cfg::env_is("PLIRON_EDGESINK_NOBACK", "0")
        && on_or_a64(p, "PLIRON_EDGESINK_NOBACK", "PLIRON_EDGESINK_NOBACK_A64");
    let k = edgesink::run_with(&mut p.clctx.func, noback);
    if k > 0 && p.dump {
        p.dump("edgesink");
    }
    k
}

fn s_esplit(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::esplit::run_with(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("esplit");
        }
    }
    k
}

// Sparse small-domain membership trees (is_whitespace/is_ascii_*
// `icmp`+`brif` chains) become one guarded `ushr` bitmask test when
// the accepted set fits a 64-bit window.
// Selects whose condition a dominating branch or the loop's edges
// decided — `edgeknown::selects`, straight after if-conversion made
// them, so the induction-variable passes see the loop without them.
/// `PLIRON_SELKNOWN_VEC` is not used on x86-64 unless
/// `PLIRON_SELKNOWN_VEC_X64=1`: it was measured on aarch64 (image), and on
/// x86-64 it costs appbench-ext lz4_roundtrip +8.4% and regex_search +1.0%
/// exact instructions with no workload better
/// (`docs/history/2026-12-25-x64-num-bigint.md` §13).
fn selknown_vec_target(p: &Pipe) -> bool {
    !p.target.is_x64() || pliron_cfg::env_is("PLIRON_SELKNOWN_VEC_X64", "1")
}

fn s_selknown(p: &mut Pipe, an: &mut Analysis) -> usize {
    crate::edgeknown::SK_VEC_TGT.with(|c| c.set(selknown_vec_target(p)));
    // `PLIRON_SELKNOWN_VEC`: the loops whose exit selects fold here (read
    // before they fold).
    let hdrs = if crate::edgeknown::selknown_vec() {
        crate::edgeknown::lane_loop_headers(&p.clctx.func)
    } else {
        Default::default()
    };
    let mut k = crate::edgeknown::selects(&mut p.clctx.func);
    // `PLIRON_SELKNOWN_IMPL=1` (opt-in): the header compares the folded
    // selects decided (a chunk's length, now a constant) go too.
    if pliron_cfg::env_is("PLIRON_SELKNOWN_IMPL", "1") {
        k += crate::edgeknown::param_cmps(&mut p.clctx.func);
    }
    // `PLIRON_SELKNOWN_VEC`: the folded selects' unfolded twins (the
    // header's `select c, p + 1, p` once the stay side reads `p + 1`) are
    // dead, and keep alive the carried `p` param loopvec cannot read.
    if k > 0 && !hdrs.is_empty() {
        crate::jumpthread::remove_dead_insts(&mut p.clctx.func, true);
        let cfg = ControlFlowGraph::with_function(&p.clctx.func);
        crate::jumpthread::remove_dead_webs(&mut p.clctx.func, &cfg, Some(&hdrs));
    }
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("selknown");
    }
    k
}

fn s_selknown2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let has_sel = p.clctx.func.layout.blocks().any(|b| {
        p.clctx.func.layout.block_insts(b).any(|i| {
            matches!(
                p.clctx.func.dfg.insts[i],
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    ..
                }
            )
        })
    });
    if !has_sel {
        return 0;
    }
    let k = crate::edgeknown::selects(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("selknown2");
        }
    }
    k
}

fn s_a64_loadsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::clifpeep::a64_sink_loads_to_first_use(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("a64_loadsink");
        }
    }
    k
}

fn s_x64_loadsink(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !p.target.is_x64() {
        return 0;
    }
    let k = crate::clifpeep::x64_sink_loads_to_use(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("x64_loadsink");
        }
    }
    k
}

// A branch repeating its only predecessor's test — see `edgeknown::retests`.
fn s_ivmerge(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::ivmerge::run(&mut p.clctx.func, an, crate::ivmerge::Amode::of(&p.target));
    if k > 0 && p.dump {
        p.dump("ivmerge");
    }
    k
}

/// `PLIRON_X=1` on any target, or on aarch64 `PLIRON_X_A64=1` (where the
/// knob was measured); the step's `Gate::Env` makes `PLIRON_X=0` off.
fn on_or_a64(p: &Pipe, x: &str, a64: &str) -> bool {
    pliron_cfg::env_is(x, "1") || (p.target.is_aarch64() && pliron_cfg::env_is(a64, "1"))
}

fn s_tzcmp(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !on_or_a64(p, "PLIRON_TZCMP", "PLIRON_TZCMP_A64") {
        return 0;
    }
    let k = crate::tzcmp::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("tzcmp");
    }
    k
}

fn s_toppage2(p: &mut Pipe, an: &mut Analysis) -> usize {
    if p.target.is_wasm() || !on_or_a64(p, "PLIRON_TOPPAGE_LATE", "PLIRON_TOPPAGE_LATE_A64") {
        return 0;
    }
    let cfg = ControlFlowGraph::with_function(&p.clctx.func);
    let n = jumpthread::fold_top_page_tests_with(&mut p.clctx.func, &cfg, true);
    if n > 0 {
        jumpthread::fold_const_branches(&mut p.clctx.func);
        jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        jumpthread::merge_chains(&mut p.clctx.func, &mut jumpthread::Cd::new());
        jumpthread::remove_dead_insts(&mut p.clctx.func, true);
        an.invalidate(&p.clctx.func);
        p.dump("toppage2");
    }
    n
}

fn s_ivscale(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::ivscale::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("ivscale");
    }
    k
}

fn s_ivstep_derived(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::ivscale::run_derived(&mut p.clctx.func, an);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("ivstep_derived");
    }
    k
}

fn s_retest(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::edgeknown::retests(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("retest");
    }
    k
}

// Slots whose last reference a late pass removed — see `deadslot`.
// `call; return` as `return_call` (native platform ABIs) — see `sibcall`.
fn s_sibcall(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !p.target.is_aarch64() && !p.target.is_x64() {
        return 0;
    }
    let k = crate::sibcall::run(&mut p.clctx.func, p.nocap, p.target);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("sibcall");
    }
    k
}

fn s_deadslot(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // `-g -O0`: every variable keeps its own slot for the debugger.
    if p.flags.keep_dbg_slots {
        return 0;
    }
    crate::deadslot::run(&mut p.clctx.func)
}

// `select (x & 1), !y, y` as `y ^ -(x & 1)` — see `selxor`.
fn s_selxor(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::selxor::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("selxor");
    }
    k
}

// A membership predicate held in a select chain — see `selset`.
fn s_selset(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::selset::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("selset");
    }
    k
}

fn s_bittab(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = bittab::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("bittab");
    }
    k
}

// Move hot->cold block-param edge copies into cold adapter blocks
// so the moves only execute when the cold edge is actually taken.
// Runs after edgefwd: its bypass has no cold check and would
// retarget straight through the adapters, putting the parallel
// copy back in the hot predecessor tail.
fn s_errcold(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::errcold(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("errcold");
    }
    k
}

fn s_coldedge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::coldedges(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("coldedges");
    }
    k
}

// Second DSE: ifconv's store→load forwarding and the late edge
// transforms rewrite a slot's last readers to the stored value,
// leaving stores the early dse saw live (e.g. the `&key` slot
// materialized for `HashMap::get`, dead once `hash_one`'s byte
// loads forward from the key value itself).
fn s_dse2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = dse::run(
        &mut p.clctx.func,
        p.noalias,
        p.scoped_na,
        p.nowrite,
        p.call_frozen,
        p.nounwind,
        an,
        p.cur_step,
        p.fname,
    );
    if k > 0 && p.dump {
        p.dump("dse2");
    }
    k
}

fn s_dse3(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = dse::run(
        &mut p.clctx.func,
        p.noalias,
        p.scoped_na,
        p.nowrite,
        p.call_frozen,
        p.nounwind,
        an,
        p.cur_step,
        p.fname,
    );
    if k > 0 && p.dump {
        p.dump("dse3");
    }
    k
}

// Edge-specialize a `jump` continuation whose param-bound loads a pred
// just stored: `entry(k).or_insert(0)`'s `*v += 1` continuation reads the
// `0` the fresh-insert edge wrote — clone the small block onto the edge
// and alias the load to the stored value so lcse/dse fold `store 0` +
// `load;+1;store` into `store 1`.
fn s_memspec(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = memspec::run(
        &mut p.clctx.func,
        an,
        p.noalias,
        p.scoped_na,
        p.nowrite,
        p.call_frozen,
    );
    if k > 0 && p.dump {
        p.dump("memspec");
    }
    k
}

// Lane-by-lane constant stores into a stack slot that whole-vector
// loads read back (rustc's `Simd` const materialization, e.g.
// hashbrown's `u8x8` special-byte checks in `reserve_rehash`) fold
// to `iconst`+`bitcast`, and the lane stores go dead.
fn s_vecslot(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = clifpeep::vecslot(&mut p.clctx.func);
    note_i128_mint(p, an, k > 0);
    if k > 0 && p.dump {
        p.dump("vecslot");
    }
    k
}

// `uextend.i64 (load.i32)` -> `uload32.i64` + `ireduce.i32`: x64
// emits movl either way, but dropping the extension vreg frees
// regalloc from coalescing it (a stray `movq` showed up in
// loop bodies). Last transform before codegen — earlier passes
// match `Opcode::Load` and must still see the load.
fn s_uload32(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::uloads32(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("uload32");
    }
    k
}


// i64 value webs whose consumers only read the low 32 bits (the
// Option<u32>/usize widenings and uloads i64 loads) re-emitted as i32 —
// wasm i64.* + i32.wrap_i64 per-iteration overhead. Runs late so the
// whole pipeline residuals are covered; clifpeep also calls it early.
fn s_dem64(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let mut k = clifpeep::dem64(&mut p.clctx.func);
    if crate::pass_enabled("PLIRON_ZXCHAIN") {
        k += clifpeep::zext_chain(&mut p.clctx.func);
    }
    if k > 0 && p.dump {
        p.dump("dem64");
    }
    k
}

// `ireduce`-only integer loads narrowed to the reduced width
// (`clifpeep::ldnarrow`): after dem64, whose i64 -> i32 demotion leaves
// `ireduce.i8 (load.i32)` tag reads. `icmp_u8narrow` first turns compares
// of two zero-extended bytes into byte compares; the reductions that makes
// are exactly the uses `ldnarrow` can turn back into plain byte loads.
fn s_ldnarrow(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // Native byte compares can fold the narrowed byte load into the cmp;
    // wasm has no i8 compare and would pay the extends back.
    let mut k = if p.target.is_x64() || p.target.is_aarch64() {
        clifpeep::icmp_u8narrow(&mut p.clctx.func)
    } else {
        0
    };
    k += clifpeep::ldnarrow(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("ldnarrow");
    }
    k
}

fn s_postinc(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut k = indvars::postinc(&mut p.clctx.func, an, 1024);
    if k > 0 {
        an.invalidate(&p.clctx.func);
    }
    k += indvars::postinc_ne(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("postinc");
    }
    k
}

// Carry `d`'s recorded facts onto `w` when `w` is `d`'s value
// everywhere — a merge carrier, an alias target, or a sunk/rebased
// replacement.
/// `Pipe::fact_bits` flag bits — which per-value fact tables `d` may
/// appear in. Stale-set bits are safe (the table probe decides); a bit
/// must never be absent while the table holds the value.
pub(crate) mod fact_bits {
    pub const DERIVED: u8 = 1;
    pub const NONNULL: u8 = 2;
    pub const FROZEN: u8 = 4;
    pub const NOALIAS: u8 = 8;
    pub const DEREF: u8 = 16;
    pub const OPERAND_FROZEN: u8 = 32;
    pub const SCOPED_NA: u8 = 64;
}

impl Pipe<'_> {
    /// Seed `fact_bits` from the already-populated fact tables — the
    /// only place bits can be missing is writes made before this `Pipe`
    /// borrowed them. Bits only gate lookups, so a stale-set bit costs
    /// one wasted probe and a missing bit is a skipped carry.
    pub fn seed_fact_bits(&mut self) {
        for v in self.derived.keys() {
            self.fact_bits[v] |= fact_bits::DERIVED;
        }
        for &v in self.nonnull.iter() {
            self.fact_bits[v] |= fact_bits::NONNULL;
        }
        for &v in self.frozen.keys() {
            self.fact_bits[v] |= fact_bits::FROZEN;
        }
        for &v in self.noalias.iter() {
            self.fact_bits[v] |= fact_bits::NOALIAS;
        }
        for &v in self.scoped_na.iter() {
            self.fact_bits[v] |= fact_bits::SCOPED_NA;
        }
        for &v in self.deref.keys() {
            self.fact_bits[v] |= fact_bits::DEREF;
        }
        for &v in self.operand_frozen.keys() {
            self.fact_bits[v] |= fact_bits::OPERAND_FROZEN;
        }
    }

    /// Re-seed one table's bit after a wholesale `*p.derived = ...`
    /// replace — the collect doesn't go through `insert`, so no bits
    /// were set along the way.
    pub fn seed_derived_bits(&mut self) {
        for v in self.derived.keys() {
            self.fact_bits[v] |= fact_bits::DERIVED;
        }
    }
}

pub(crate) fn carry_one(p: &mut Pipe, d: Value, w: Value) {
    p.carry_log.push((d, w));
    // `nonnull` and `derived` are site facts — `!nonnull`/inbounds mark a
    // load result as non-null *or poison* at the point that justified it.
    // Carrying them to a value defined outside that site leaks the
    // guarantee into code the fact never covered: a `!nonnull` `Some`-arm
    // payload read unified with an unguarded `Option` niche load made
    // `jtround` fold a real null test (serde_derive `get_member`). Carry
    // only where `d`'s definition still covers `w`'s — same block, `d`
    // first (a param "def" is the block head).
    // The coverage check below only matters when `d` carries a site
    // fact (derived/nonnull); most carried pairs have neither, so gate
    // the two `try_value_def` + `pp_block` lookups on the fact bits.
    let bits = p.fact_bits[d];
    if bits & (fact_bits::DERIVED | fact_bits::NONNULL) != 0 {
        let dbase = p.derived.get(&d).copied();
        let dnn = p.nonnull.contains(&d);
        if dbase.is_some() || dnn {
            let (pd, covered) = {
                use cranelift_codegen::ir::ProgramPoint;
                let f = &p.clctx.func;
                // `try_value_def` skips reserved/stale values and doesn't
                // chase aliases (`value_def` resolves unchecked and panics
                // on chains ending at a tombstone); an alias def just falls
                // through to no-carry. Program points compare in O(1): a
                // param's point is its block head, which orders before
                // every inst in the block — the same ordering the old
                // inst-index scan gave.
                let pp = |v: Value| match f.dfg.try_value_def(v) {
                    // A def may be detached (removed from the layout) while
                    // its value still exists — `pp_block`/`pp_cmp` panic on
                    // those, where the old position scan returned `None`.
                    Some(ValueDef::Result(i, _)) if f.layout.inst_block(i).is_some() => {
                        Some(ProgramPoint::Inst(i))
                    }
                    Some(ValueDef::Param(b, _)) if f.layout.is_block_inserted(b) => {
                        Some(ProgramPoint::Block(b))
                    }
                    _ => None,
                };
                let pd = pp(d);
                match (pd, pp(w)) {
                    (Some(a), Some(b)) => (
                        pd,
                        f.layout.pp_block(a) == f.layout.pp_block(b)
                            && f.layout.pp_cmp(a, b) != std::cmp::Ordering::Greater,
                    ),
                    _ => (pd, false),
                }
            };
            if covered {
                if let Some(b) = dbase {
                    p.derived.insert(w, b);
                    p.fact_bits[w] |= fact_bits::DERIVED;
                }
                if dnn {
                    if crate::config::tracing_on()
                        && tracing::enabled!(target: "pliron::pipeline", tracing::Level::DEBUG)
                    {
                        let dd = p
                            .clctx
                            .func
                            .dfg
                            .value_def(d)
                            .inst()
                            .map(|i| p.clctx.func.dfg.display_inst(i).to_string());
                        let wd = p
                            .clctx
                            .func
                            .dfg
                            .value_def(w)
                            .inst()
                            .map(|i| p.clctx.func.dfg.display_inst(i).to_string());
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::pipeline", "nndbg carry {w} <- {d} [{}] w={wd:?} d={dd:?}", p.cur_step)
                        };
                    }
                    p.nonnull.insert(w);
                    p.fact_bits[w] |= fact_bits::NONNULL;
                }
            } else if let Some(s) = pd.or_else(|| {
                // Level 2: the fact still holds at `d`'s uses, now `w`'s;
                // keep it with `d`'s site and `NonNull` answers by
                // dominance. A merged original's instruction is usually
                // already gone (GVN removed it); its block, if it still
                // stands, is the next anchor: every point the inst
                // dominated it dominates too, and a path-conditional fact
                // (a guarded `!nonnull` load) is conditioned by a branch
                // that dominates the whole block.
                use cranelift_codegen::ir::ProgramPoint;
                let f = &p.clctx.func;
                match f.dfg.try_value_def(d) {
                    Some(ValueDef::Result(i, _)) => f
                        .layout
                        .inst_block(i)
                        .filter(|&b| f.layout.is_block_inserted(b))
                        .map(ProgramPoint::Block),
                    _ => None,
                }
            }) {
                if let Some(b) = dbase {
                    p.site_facts.add_derived(w, b, s);
                }
                if dnn {
                    p.site_facts.add_nonnull(w, s);
                }
            }
        }
    }
    // `d`'s own site-qualified facts hold at the same sites for `w`.
    if let Some(ss) = p.site_facts.nonnull.get(&d).cloned() {
        for s in ss {
            p.site_facts.add_nonnull(w, s);
        }
    }
    if let Some(ds) = p.site_facts.derived.get(&d).cloned() {
        for (b, s) in ds {
            p.site_facts.add_derived(w, b, s);
        }
    }
    // Read before `w` joins `noalias` below: the scoped carry asks whether
    // `w` was function-wide `noalias` on its own. Asked afterwards the
    // answer was always yes, the scope was dropped, and a value that took
    // an inlined callee's region-scoped `noalias` became a function-wide
    // (isolated) root: licm hoisted loads of it out of loops that write
    // the same memory through the caller's name (regex, json, protobuf
    // and html-rewriter miscompiled under `PLIRON_SCOPED_NOALIAS=1` once
    // the scoped params lived long enough to be carried).
    let w_wide = p.noalias.contains(&w) && !p.scoped_na.contains(&w);
    if bits & fact_bits::NOALIAS != 0 && p.noalias.contains(&d) {
        p.noalias.insert(w);
        p.fact_bits[w] |= fact_bits::NOALIAS;
    }
    // A region-scoped `noalias` (an inlined callee's param) carried onto a
    // value that is function-wide `noalias` (the caller's own `&mut`
    // param) must not scope it down: the wider fact is the stronger one
    // and still holds. regex's `next_state` lost `qcur`/`qnext` from
    // loadfwd's isolated roots this way once `exec_byte` was inlined, and
    // reloaded the sparse set's four fields per decoded varint.
    if bits & fact_bits::SCOPED_NA != 0 && p.scoped_na.contains(&d) && !w_wide {
        p.scoped_na.insert(w);
        p.fact_bits[w] |= fact_bits::SCOPED_NA;
    }
    if bits & fact_bits::FROZEN != 0
        && let Some(&f) = p.frozen.get(&d)
    {
        p.frozen.insert(w, f);
        p.fact_bits[w] |= fact_bits::FROZEN;
    }
    // A scoped value's `deref` is its region's claim (an inlined `&self`
    // callee's param: read-only while the clone runs). On a value that
    // stays function-wide `noalias` (the caller's own `&mut self`, which
    // the param was folded into) it would read "never written in this
    // function": licm hoisted a load of a `Vec` field out of the loop that
    // pushes to it (regex-syntax `HeapVisitor::visit`, a crash). Nor does
    // a carried fact replace one `w` already has.
    if bits & fact_bits::DEREF != 0
        && let Some(&x) = p.deref.get(&d)
        && !(p.scoped_na.contains(&d) && w_wide)
        && !p.deref.contains_key(&w)
    {
        p.deref.insert(w, x);
        p.fact_bits[w] |= fact_bits::DEREF;
    }
    if bits & fact_bits::OPERAND_FROZEN != 0
        && let Some(v) = p.operand_frozen.get(&d)
    {
        let v = v.clone();
        // `PLIRON_LICM_FROZEN_LOOP=1`: both claims hold for the merged
        // value (quicksort's two partition clones each freeze `*v` for
        // their own region); a replace kept only the last one carried.
        if pliron_cfg::env_is("PLIRON_LICM_FROZEN_LOOP", "1")
            && let Some(old) = p.operand_frozen.get_mut(&w)
        {
            for r in v {
                if !old.contains(&r) {
                    old.push(r);
                }
            }
        } else {
            p.operand_frozen.insert(w, v);
        }
        p.fact_bits[w] |= fact_bits::OPERAND_FROZEN;
    }
}

/// After a pass merged values, re-key their users (`clifpeep::rekey`)
/// so instructions that became identical are aliased now rather than by
/// a later `dgvn` (docs/codegen-plan.md, "equality as an invariant").
/// Default since 11-03 (held-out 0.994 [0.990, 0.998] of base, regex
/// 0.973, json 0.983, nothing worse); `PLIRON_REKEY=0` disables.
fn rekey_after(p: &mut Pipe, merged: impl IntoIterator<Item = Value>) {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| !pliron_cfg::env_is("PLIRON_REKEY", "0"));
    if !*ON {
        return;
    }
    let k = clifpeep::rekey(&mut p.clctx.func, merged);
    if k > 0 && p.dump {
        p.dump("rekey");
    }
}

fn carry_pmap(p: &mut Pipe, pmap: &FxHashMap<Value, Value>) {
    // Resolve each pmap link once: chasing per `derived` key walked the
    // chain O(|pmap|) per key — quadratic on functions that drop many
    // params. Memoized resolution is O(|pmap| + |derived|).
    let resolve = |start: Value, memo: &mut FxHashMap<Value, Value>| -> Value {
        if let Some(&r) = memo.get(&start) {
            return r;
        }
        let mut v = start;
        let mut path = Vec::new();
        let r = loop {
            if let Some(&r) = memo.get(&v) {
                break r;
            }
            match pmap.get(&v) {
                Some(&w) if path.len() <= pmap.len() => {
                    path.push(v);
                    v = w;
                }
                _ => break v,
            }
        };
        for &x in &path {
            memo.insert(x, r);
        }
        memo.insert(start, r);
        r
    };
    let mut memo: FxHashMap<Value, Value> = FxHashMap::default();
    // `x` derived from a dropped param is derived from its carrier, and
    // a dropped param's own base moves to the carrier too.
    let keys: Vec<Value> = p.derived.keys().collect();
    for x in keys {
        if let Some(&b) = p.derived.get(&x) {
            let b = resolve(b, &mut memo);
            p.derived.insert(x, b);
        }
    }
    // `pmap[d] = w` makes `w` `d`'s value on every path — the merge
    // invariant — so `d`'s recorded facts hold of `w` too, whatever the
    // merge kind (a phase-A carrier, a deduped sibling, or a
    // materialized `f(siblings)` tree).
    for (&d, &w) in pmap {
        let w = resolve(w, &mut memo);
        carry_one(p, d, w);
    }
}

/// `change_to_alias(d, w)` makes `w` `d`'s value everywhere, so facts
/// keyed on `d` transfer to `w`. Two dozen passes alias values; rather
/// than plumbing a merge map out of each, scan the alias table after
/// mutating steps — re-carrying an already-carried pair is idempotent,
/// and `an.carried` skips pairs already handled.
/// Carry facts across `p.renames` (see the field): one `carry_pmap` per
/// "layer" so an original cloned into several survivors reaches all of
/// them. `carry_pmap` copies the facts of its key to its value, so the
/// maps are keyed by the original.
/// `brif c` with `c` wider than i8 becomes `brif (icmp ne c, 0)`; see
/// the call site in `s_egraph`. Returns the branches rewritten.
/// `egraph_recanon` for the unit test.
pub fn egraph_recanon_for_test(func: &mut Function) -> usize {
    egraph_recanon(func)
}

fn egraph_recanon(func: &mut Function) -> usize {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::{InstBuilder, InstructionData, types};
    let mut todo: Vec<(Inst, Value)> = Vec::new();
    for b in func.layout.blocks() {
        if let Some(t) = func.layout.last_inst(b)
            && let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
        {
            let c = func.dfg.resolve_aliases(arg);
            let ty = func.dfg.value_type(c);
            if ty.is_int() && !ty.is_vector() && ty.bits() > 8 {
                todo.push((t, c));
            }
        }
    }
    let n = todo.len();
    for (t, c) in todo {
        let ty = func.dfg.value_type(c);
        let mut pos = FuncCursor::new(func).at_inst(t);
        let z = pos.ins().iconst(ty, 0);
        let cc = pos.ins().icmp(IntCC::NotEqual, c, z);
        debug_assert_eq!(pos.func.dfg.value_type(cc), types::I8);
        if let InstructionData::Brif { arg, .. } = &mut pos.func.dfg.insts[t] {
            *arg = cc;
        }
    }
    n
}

fn carry_renames(p: &mut Pipe) {
    if p.renames.is_empty() {
        return;
    }
    let renames = std::mem::take(&mut p.renames);
    // A clone (`is_clone`) computes the original's value on the
    // original's paths (its uses are the original's, rewritten), so the
    // site facts `carry_one` only copies within a block hold for it
    // wherever it was placed: copy derived/non-null outright, then the
    // rest through `carry_one`. A merge (GVN to an earlier equal value,
    // a rewrite) is not: the survivor also has its own, earlier uses,
    // and a `!nonnull` load's site fact must not reach those (the
    // serde_derive `get_member` fold `carry_one` documents). Merges go
    // through `carry_one`'s site rule only. `PLIRON_CLONE_SITEFACTS=0`
    // keeps the site rule for clones too.
    let site_free = !pliron_cfg::env_is("PLIRON_CLONE_SITEFACTS", "0");
    let mut remap: FxHashMap<Value, Value> = FxHashMap::default();
    for &(survivor, original, is_clone) in &renames {
        if survivor == original {
            continue;
        }
        remap.entry(original).or_insert(survivor);
        if is_clone && site_free {
            let bits = p.fact_bits[original];
            if bits & fact_bits::DERIVED != 0
                && let Some(&b) = p.derived.get(&original)
            {
                p.derived.insert(survivor, b);
                p.fact_bits[survivor] |= fact_bits::DERIVED;
            }
            if bits & fact_bits::NONNULL != 0 && p.nonnull.contains(&original) {
                p.nonnull.insert(survivor);
                p.fact_bits[survivor] |= fact_bits::NONNULL;
            }
        }
        carry_one(p, original, survivor);
    }
    // Bases that were replaced (the egraph's merges) move to the survivor.
    let keys: Vec<Value> = p.derived.keys().collect();
    for x in keys {
        if let Some(&b) = p.derived.get(&x)
            && let Some(&nb) = remap.get(&b)
        {
            p.derived.insert(x, nb);
        }
    }
}

fn carry_aliases(p: &mut Pipe, an: &mut Analysis) {
    // Steps that wrote no aliases since the last scan can't have new
    // (alias, root) pairs — most mutating steps don't alias anything,
    // so the backlog walk is usually dead work.
    let dirty = p.clctx.func.dfg.alias_writes();
    if dirty.len() == an.alias_wm {
        return;
    }
    if p.derived.is_empty()
        && p.nonnull.is_empty()
        && p.noalias.is_empty()
        && p.frozen.is_empty()
        && p.deref.is_empty()
        && p.operand_frozen.is_empty()
        && p.lifetimes.is_empty()
    {
        // Don't advance the watermark here: a later step may add a fact
        // map entry without touching aliases, and this backlog's pairs
        // still need carrying then.
        return;
    }
    let wm = an.alias_wm;
    an.alias_wm = dirty.len();
    let func = &p.clctx.func;
    let pairs: Vec<(Value, Value)> = dirty[wm..]
        .iter()
        .copied()
        .filter_map(|v| {
            // Tombstone chains from deleted defs dead-end at reserved
            // targets — `resolve_aliases` panics there; just skip them.
            // Re-aliased values repeat in `dirty`; each new write is a
            // fresh pair candidate regardless.
            let r = func.dfg.try_resolve_aliases(v)?;
            (r != v && !an.carried.contains(&(v, r))).then_some((v, r))
        })
        .collect();
    for (d, w) in &pairs {
        an.carried.insert((*d, *w));
        carry_one(p, *d, *w);
    }
}

fn s_webmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let (k, pmap) = clifpeep::webmerge(&mut p.clctx.func);
    if k > 0 {
        carry_pmap(p, &pmap);
        rekey_after(p, pmap.values().copied());
        if p.dump {
            p.dump("webmerge");
        }
    }
    k
}

fn s_armmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    armmerge::run(&mut p.clctx.func)
}

// Conditional invariant code motion: an unconditional pure inst both
// brif arms compute exists on every path through the diamond — hoist
// one copy into the predecessor (GVNHoist; eggcc's cicm extracting
// shared `if`-input terms). Shrinks arms toward armmerge's isomorphic
// shape, so it runs just ahead of it.
fn s_copypair(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.simd || p.target.is_x64() {
        return 0;
    }
    let k = copypair::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("copypair");
    }
    k
}

fn s_memwide(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.simd || !(p.target.is_x64() || p.target.is_aarch64()) {
        return 0;
    }
    let k = memwide::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("memwide");
    }
    k
}

fn s_storemerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = storemerge::run(&mut p.clctx.func, p.target);
    if k > 0 && p.dump {
        p.dump("storemerge");
    }
    k
}

fn s_vstpair(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // aarch64-only for now: the transform is motivated by `stp`'s scaled
    // immediate missing 4-mod-8 element starts there, and `stur q` is the
    // unaligned-capable encoding that recovers the store. x64 already has
    // unaligned integer pair stores as ordinary movs, so the premise does
    // not transfer directly.
    if !p.simd || !p.target.is_aarch64() {
        return 0;
    }
    let k = vstpair::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("vstpair");
    }
    k
}

fn s_nstmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.simd || !p.target.is_aarch64() {
        return 0;
    }
    crate::ldn::run_narrow(&mut p.clctx.func)
}

fn s_ldn(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.simd || !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::ldn::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("ldn");
    }
    k
}

fn s_ldmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = ldmerge::run(&mut p.clctx.func);
    p.stats.merged += k;
    k
}

fn s_insload(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if p.target.is_wasm() || !p.simd {
        return 0;
    }
    let k = ldmerge::merge_insertlane_loads(&mut p.clctx.func);
    p.stats.merged += k;
    k
}

fn s_insfma(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if p.target.is_wasm() || !p.simd || (!p.target.is_aarch64() && !loopvec_wc(p).fma) {
        return 0;
    }
    let k = ldmerge::merge_insertlane_fma(&mut p.clctx.func);
    p.stats.merged += k;
    k
}

fn s_stmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = stmerge::run(&mut p.clctx.func);
    p.stats.merged += k;
    k
}

fn s_localdse(p: &mut Pipe, _an: &mut Analysis) -> usize {
    dse::local_redundant_stores(&mut p.clctx.func)
}

fn s_domstore(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (cfg, _) = an.cfg_dt(&p.clctx.func);
    domstore::run(&mut p.clctx.func, cfg, p.noalias)
}

fn s_alpharange(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (cfg, _) = an.cfg_dt(&p.clctx.func);
    let k = alpharange::run(&mut p.clctx.func, cfg);
    if k > 0 {
        an.invalidate(&p.clctx.func);
    }
    k
}

fn s_scalarunroll2(p: &mut Pipe, an: &mut Analysis) -> usize {
    scalarunroll2::run(&mut p.clctx.func, an)
}

fn s_widenpair(p: &mut Pipe, _an: &mut Analysis) -> usize {
    loadfwd::widen_narrow_load_pairs(&mut p.clctx.func)
}

fn s_cmpmerge(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = cmpmerge::run(&mut p.clctx.func, an);
    p.stats.merged += k;
    k
}

fn s_orcmp(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = orcmp::run(&mut p.clctx.func, an);
    if k > 0 {
        p.stats.merged += k;
        if p.dump {
            p.dump("orcmp");
        }
    }
    k
}

fn s_cicm(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = cicm::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("cicm");
    }
    k
}

// Loop count tests against a wide constant rematerialize it per
// iteration; compare `(a - j0) cc (K - j0)` instead — the bound is
// a non-constant preheader value codegen pins in a register. Runs
// late (after loop rotation) so latch-copied tests are covered.
fn s_boundcmp(p: &mut Pipe, an: &mut Analysis) -> usize {
    // x64 `cmp reg, imm32` sign-extends the immediate, so unsigned bounds
    // up to i32::MAX compare for free — the countdown only earns its
    // extra param and isub past that. Other targets keep the old floor.
    let kmin = if p.target.is_x64() { i32::MAX as i64 + 1 } else { 4096 };
    let k = indvars::boundcmp(&mut p.clctx.func, an, kmin);
    if k > 0 && p.dump {
        p.dump("boundcmp");
    }
    k
}

// Dead self-feed recurrences — boundcmp's countdown replaces the
// bound-tested iv with `rem`, leaving the iv's `+=` update feeding
// only its own edge arg. Runs after boundcmp/looprot.
fn s_selfarg(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::selfarg(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("selfarg");
    }
    k
}

// Small `br_table`s become `icmp eq`+`brif` chains: the table
// dispatch is ~8 instructions plus an indirect-branch prediction
// per execution, which dominates iterator state machines (e.g.
// `SplitWhitespace::next`'s per-char discriminant dispatch).
// Runs last so nothing un-does the chains and adapters/edge
// forwarding have already collapsed the surrounding shape.
fn s_brchain(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if p.target.cheap_br_table() {
        // wasm has a real `br_table`; chains only add compares.
        return 0;
    }
    // `PLIRON_JT_SHAPE` (default on): cluster-aware chains, profile-ordered
    // tests, hot-case peeling (brchain::run_with). `=0` is the kill switch.
    let shape = crate::config::config().is("PLIRON_JT_SHAPE", "1");
    let k = brchain::run_with(&mut p.clctx.func, Some(p.prof), shape, p.target.is_x64());
    if k > 0 && p.dump {
        p.dump("brchain");
    }
    k
}

// Merge disjoint-lifetime explicit slots — last, so slot references
// cloned by earlier passes are all accounted for before sharing.
fn s_uninitcopy(p: &mut Pipe, an: &mut Analysis) -> usize {
    let cfg = an.cfg(&p.clctx.func);
    let k = crate::uninitcopy::run(&mut p.clctx.func, cfg);
    if k > 0 {
        p.dump("uninitcopy");
    }
    k
}

fn s_slotmerge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // `-g -O0`: every variable keeps its own slot for the debugger.
    if p.flags.keep_dbg_slots {
        return 0;
    }
    let stats = crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO);
    let smdbg = crate::config::tracing_on()
        && tracing::enabled!(target: "pliron::slotmerge", tracing::Level::DEBUG);
    let before: u64 = (stats || smdbg)
        .then(|| {
            p.clctx
                .func
                .sized_stack_slots
                .values()
                .map(|d| d.size as u64)
                .sum()
        })
        .unwrap_or(0);
    if env_set("PLIRON_SM_INFO_FN") || env_set("PLIRON_SM_INFO") {
        slotmerge::CUR_FN.with(|c| *c.borrow_mut() = p.fname.to_string());
    }
    let k = if p.clctx.func.dfg.num_insts() > giant_max()
        && !env_is("PLIRON_GIANT_SLOTMERGE", "0")
    {
        slotmerge::run_giant(
            &mut p.clctx.func,
            p.nowrite,
            p.lifetimes,
            p.nocap,
            &p.edge_kills,
            &p.target,
        )
    } else {
        slotmerge::run_with(
            &mut p.clctx.func,
            p.nowrite,
            p.lifetimes,
            p.nocap,
            &p.edge_kills,
            &p.target,
        )
    };
    if k > 0 {
        p.slots_merged = true;
    }
    if smdbg {
        let after: u64 = p
            .clctx
            .func
            .sized_stack_slots
            .values()
            .map(|d| d.size as u64)
            .sum();
        tracing::debug!(target: "pliron::slotmerge", "slotmerge-fn {} merged={k} {before}->{after}B", p.fname);
    }
    if stats {
        let after: u64 = p
            .clctx
            .func
            .sized_stack_slots
            .values()
            .map(|d| d.size as u64)
            .sum();
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "slotmerge {k} {before}->{after}B {} {}",
                p.nocap.len(),
                p.fname
            )
        };
    }
    if k > 0 && p.dump {
        p.dump("slotmerge");
    }
    k
}

// `call %Mem{cpy,move,set}(dst, src, iconst n)` for small n becomes inline
// unaligned load/store chunks — rustc's element-wise copy intrinsics reach
// CLIF with a runtime len that only folds to `iconst` here.
/// `mintrip2`: only where `PLIRON_SELKNOWN_VEC` applies (`selknown_vec_target`).
fn s_mintrip2(p: &mut Pipe, an: &mut Analysis) -> usize {
    if !selknown_vec_target(p) {
        return 0;
    }
    s_mintrip(p, an)
}

fn s_mintrip(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::mintrip::run(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("mintrip");
    }
    k
}

fn s_mintrip_step(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::mintrip::run_step_vec(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("mintrip_step");
    }
    k
}

fn s_stkorder(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.target.is_wasm() {
        return 0;
    }
    let k = crate::stkorder::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("stkorder");
    }
    k
}

fn s_xorcancel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::xorcancel::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("xorcancel");
    }
    k
}

fn s_demand(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::demand::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("demand");
    }
    k
}

fn s_demanded(p: &mut Pipe, an: &mut Analysis) -> usize {
    let la = an.cfg_dt_la(&p.clctx.func).la;
    let k = crate::demanded::run_with(&mut p.clctx.func, &p.target, la);
    if k > 0 {
        p.dump("demanded");
    }
    k
}

fn s_satclamp(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = {
        let (cfg, dt) = an.cfg_dt(&p.clctx.func);
        crate::satclamp::run_with(&mut p.clctx.func, cfg, dt, &p.target)
    };
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("satclamp");
    }
    k
}

fn s_rangechk(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = {
        let (cfg, dt) = an.cfg_dt(&p.clctx.func);
        crate::rangechk::run(&mut p.clctx.func, cfg, dt)
    };
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("rangechk");
    }
    k
}

fn s_demshift(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // The rewrite is a mask move unless the selector folds the new
    // truncate-before-shift into the shift. aarch64 does (`ubfiz`);
    // x64 and wasm would pay the same one mask instruction as before.
    if !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::demanded::shiftxor(&mut p.clctx.func);
    if k > 0 {
        p.dump("demshift");
    }
    k
}

fn s_memcmpk(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let little = p.isa.endianness() == cranelift_codegen::ir::Endianness::Little;
    let k = crate::memcmpk::run_with(&mut p.clctx.func, p.fn_names, p.fname, p.const_tables, little);
    if k > 0 {
        p.dump("memcmpk");
    }
    k
}

fn s_clif_constload(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let little = p.isa.endianness() == cranelift_codegen::ir::Endianness::Little;
    let k = crate::memcmpk::fold_const_loads(&mut p.clctx.func, p.const_tables, little);
    if k > 0 {
        p.dump("clif_constload");
    }
    k
}

fn s_memcall(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = clifpeep::memcall(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("memcall");
    }
    k
}

// Leaf `return` blocks that share a `brif` with a loop header are
// colder than the loop: mark them cold so the emitted RPO order puts
// them last and the loop arm falls through. Runs last — it's pure
// layout metadata, so nothing downstream needs to see it.
fn s_coldret(p: &mut Pipe, an: &mut Analysis) -> usize {
    let (cfg, domtree) = an.cfg_dt(&p.clctx.func);
    let k = clifpeep::coldrets(&mut p.clctx.func, cfg, domtree);
    if k > 0 && p.dump {
        p.dump("coldrets");
    }
    k
}

/// The target folds `base + reg*{1,2,4,8}` into a memory addressing mode
/// (x86 SIB; aarch64 extended-register offset). wasm/riscv compute
/// addresses explicitly — stepped pointer IVs still pay off there.
/// Callers whose emit target differs from `isa` (the wasm path keeps a
/// host ISA purely for bookkeeping) pass their own `Pipe::amode_scale`.

fn s_indvars(p: &mut Pipe, an: &mut Analysis) -> usize {
    indvars::run(&mut p.clctx.func, an, &p.target, p.derived)
}

fn s_zipiv(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Each CFG-changing sweep leaves the analyses stale: recompute and
    // sweep again (one sweep per folded loop, bounded).
    let mut k = 0;
    for _ in 0..16 {
        let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(&p.clctx.func);
        let (n, changed) = crate::zipiv::run(&mut p.clctx.func, cfg, dt, la);
        k += n;
        if !changed {
            break;
        }
        an.invalidate(&p.clctx.func);
    }
    if k > 0 && p.dump {
        p.dump("zipiv");
    }
    k
}

fn s_ivcmp(p: &mut Pipe, an: &mut Analysis) -> usize {
    let CfgDtLa { dt, la, .. } = an.cfg_dt_la(&p.clctx.func);
    let k = crate::ivcmp::run(&mut p.clctx.func, dt, la);
    if k > 0 {
        // New insts: drop the cached use lists (the CFG is unchanged).
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("ivcmp");
        }
    }
    k
}

fn s_loopdel(p: &mut Pipe, an: &mut Analysis) -> usize {
    loopdel::run(&mut p.clctx.func, an)
}

fn s_ivalign(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = ivalign::run(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("ivalign");
    }
    k
}

fn s_bumpedge(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = bumpedge::run(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("bumpedge");
    }
    k
}

fn s_ivretro(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = ivretro::run(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("ivretro");
    }
    k
}

fn s_ivptr(p: &mut Pipe, an: &mut Analysis) -> usize {
    // x86-64 folds `base + i * s` into the access: keep the index where
    // two or more pointers follow it (opt-in, `ivptr::run_index`).
    let mut k = 0;
    if p.target.is_x64() && pliron_cfg::env_is("PLIRON_IVPTR_X64IDX", "1") {
        k += crate::ivptr::run_index(&mut p.clctx.func, an);
    }
    // `PLIRON_IVPTR_PARAM=1` any target; on aarch64 by default
    // (`PLIRON_IVPTR_PARAM_A64`, where it was measured); `=0` off everywhere.
    let param = !pliron_cfg::env_is("PLIRON_IVPTR_PARAM", "0")
        && (pliron_cfg::env_is("PLIRON_IVPTR_PARAM", "1")
            || (p.target.is_aarch64() && pliron_cfg::env_is("PLIRON_IVPTR_PARAM_A64", "1")));
    let k = k + crate::ivptr::run_with(&mut p.clctx.func, an, param);
    if k > 0 {
        p.dump("ivptr");
    }
    k
}

fn s_ivptr2(p: &mut Pipe, an: &mut Analysis) -> usize {
    let mut k = crate::ivptr::run_def(&mut p.clctx.func, an);
    if k > 0 {
        k += crate::ivdown::run_with(&mut p.clctx.func, an, true);
        p.dump("ivptr2");
    }
    k
}

fn s_offcancel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    if !p.target.amode_scale() || p.target.amode_index_disp() {
        return 0;
    }
    let k = crate::offcancel::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("offcancel");
    }
    k
}

fn s_armhoist(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Opt-in, measured on wasm only.
    if !p.target.is_wasm() {
        return 0;
    }
    let k = {
        let CfgDtLa { cfg, la, .. } = an.cfg_dt_la(&p.clctx.func);
        crate::armhoist::run(&mut p.clctx.func, cfg, la)
    };
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("armhoist");
    }
    k
}

fn s_vrp2(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Wasm only, a measurement boundary (native was not timed);
    // `PLIRON_VRP2_NATIVE=1` (opt-in) runs it on native too.
    static NATIVE: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| crate::env_is("PLIRON_VRP2_NATIVE", "1"));
    if !p.target.is_wasm() && !*NATIVE {
        return 0;
    }
    let k = crate::vrp::run_with(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("vrp2");
    }
    k
}

fn s_vrp0(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Assume edges exist on wasm only (see `s_unreach0`).
    if !unreach_early(p) || !unreach::has_assume_edge(&p.clctx.func) {
        return 0;
    }
    let k = crate::vrp::run_with(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("vrp0");
    }
    k
}

fn s_vrpf(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::vrp::run_facts_only(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        p.dump("vrpf");
    }
    k
}

fn s_subxor(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::subxor::run(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        p.dump("subxor");
    }
    k
}

fn s_vrp(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::vrp::run_with(&mut p.clctx.func, an, p.vfacts);
    if k > 0 {
        p.dump("vrp");
    }
    k
}

fn s_vrp_post_iv(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::vrp::run_with_opts(&mut p.clctx.func, an, p.vfacts, true);
    if k > 0 {
        crate::jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        an.invalidate(&p.clctx.func);
        if p.target.is_x64() || pliron_cfg::env_is("PLIRON_ADDRDIST", "1") {
            let _ = crate::clifpeep::addrdist(&mut p.clctx.func, &p.target);
            an.invalidate(&p.clctx.func);
        }
        p.dump("vrp_post_iv");
    }
    k
}

fn s_vrp_late(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::vrp::run_with_opts(&mut p.clctx.func, an, p.vfacts, true);
    if k > 0 {
        crate::jumpthread::remove_unreachable_blocks(&mut p.clctx.func);
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("vrp_late");
        }
    }
    k
}

// Cold `call f(..); trap` tails of one callee share one block per
// function (`panicstub`); members keep their argument setup and jump.
fn s_exnconst(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::exnconst::run(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("exnconst");
        }
    }
    k
}

fn s_coldremat(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Native only (no register pressure to relieve on wasm).
    if !p.target.has_regalloc() || !on_or_a64(p, "PLIRON_COLDREMAT", "PLIRON_COLDREMAT_A64") {
        return 0;
    }
    let k = clifpeep::cold_remat(&mut p.clctx.func);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("coldremat");
        }
    }
    k
}

// An inlined callee's `resume`, an invoke of the site's cleanup pad, is a
// jump to that pad (`ehresume`, `PLIRON_EHRESUME=1`).
fn s_ehresume(p: &mut Pipe, an: &mut Analysis) -> usize {
    if p.target.is_wasm() {
        return 0;
    }
    let k = crate::ehresume::run(&mut p.clctx.func, p.fn_names);
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("ehresume");
        }
    }
    k
}

fn s_panicstub(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Native only: never run or measured on wasm.
    if p.target.is_wasm() {
        return 0;
    }
    let k = crate::panicstub::run(&mut p.clctx.func, pliron_cfg::env_is("PLIRON_COLDCOPY", "1"));
    if k > 0 {
        an.invalidate(&p.clctx.func);
        if p.dump {
            p.dump("panicstub");
        }
    }
    k
}

fn s_padslot(p: &mut Pipe, an: &mut Analysis) -> usize {
    // Native only: the callee-save pressure it relieves is a frame
    // concept; wasm has no prologue saves.
    if p.target.is_wasm() {
        return 0;
    }
    let k = crate::padslot::run(&mut p.clctx.func, an, crate::target::ptr_type(&p.target));
    if k > 0 && p.dump {
        p.dump("padslot");
    }
    k
}

fn s_eqedge(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::eqedge::run(&mut p.clctx.func);
    if k > 0 && p.dump {
        p.dump("eqedge");
    }
    k
}

fn s_argtail(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::argtail::run(&mut p.clctx.func, an);
    if k > 0 && p.dump {
        p.dump("argtail");
    }
    k
}

fn s_brhint(p: &mut Pipe, an: &mut Analysis) -> usize {
    crate::brhint::run(&mut p.clctx.func, an)
}

fn s_loopplace(p: &mut Pipe, an: &mut Analysis) -> usize {
    crate::loopplace::run(&mut p.clctx.func, an)
}

fn s_ivexit(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::scev::exit_values(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("ivexit");
    }
    k
}

fn s_scev(p: &mut Pipe, an: &mut Analysis) -> usize {
    crate::scev::census(&p.clctx.func, an)
}

fn s_ivdown(p: &mut Pipe, an: &mut Analysis) -> usize {
    let k = crate::ivdown::run(&mut p.clctx.func, an);
    if k > 0 {
        p.dump("ivdown");
    }
    k
}

fn s_brifsel(p: &mut Pipe, _an: &mut Analysis) -> usize {
    let k = crate::brifsel::run(&mut p.clctx.func);
    if k > 0 {
        p.dump("brifsel");
    }
    k
}

fn s_bytescan(p: &mut Pipe, an: &mut Analysis) -> usize {
    // aarch64 only: the movemask lowering (`ushr`/`unarrow`) is tuned there.
    if !p.simd || !p.target.is_aarch64() {
        return 0;
    }
    let k = crate::bytescan::run(&mut p.clctx.func, an, p.const_tables);
    if k > 0 {
        p.dump("bytescan");
    }
    k
}

fn s_revcmp(p: &mut Pipe, _an: &mut Analysis) -> usize {
    // Wasm only, a measurement boundary: native was not timed.
    if !p.target.is_wasm() {
        return 0;
    }
    revcmp::run(&mut p.clctx.func)
}

fn s_regionfold(p: &mut Pipe, _an: &mut Analysis) -> usize {
    regionfold::run(&mut p.clctx.func)
}

fn s_looprot(p: &mut Pipe, an: &mut Analysis) -> usize {
    if wasm_small_fn(p, an) {
        return 0;
    }
    // `=0` turns each off on every target (the `_A64` default included).
    let chain = looprot::Chain {
        xpred: pliron_cfg::pass_enabled("PLIRON_LOOPROT_XPRED")
            && on_or_a64(p, "PLIRON_LOOPROT_XPRED", "PLIRON_LOOPROT_XPRED_A64"),
        succsink: pliron_cfg::pass_enabled("PLIRON_LOOPROT_SUCCSINK")
            && on_or_a64(p, "PLIRON_LOOPROT_SUCCSINK", "PLIRON_LOOPROT_SUCCSINK_A64"),
    };
    let k = looprot::run(&mut p.clctx.func, an, p.derived, p.prof, chain);
    p.dump("looprot");
    k
}

const JT: Gate = Gate::Flag(FlagId::Jumpthread);

// r[impl clif.step.order]
pub static DEFAULT: std::sync::LazyLock<Vec<Step>> = std::sync::LazyLock::new(|| {
    vec![
        // Before any block merge: see `s_scopedfwd`.
        step("scopedfwd", "loadfwd", Gate::OptIn("PLIRON_SCOPED_NOALIAS"), s_scopedfwd)
            .needs(shape::LOAD),
        // Before anything merges or copies cleanup code: an inlined `resume`
        // (`try_call _Unwind_Resume` into the site's cleanup pad) becomes a
        // jump to the pad, so the chains ahead of it can merge.
        step("ehresume", "ehresume", Gate::OptIn("PLIRON_EHRESUME"), s_ehresume).needs(shape::CALL),
        // `assume` branches are consumed before anything can trip over
        // them: an `assume(c <= char::MAX)` branch between a decode join
        // and its use kept jumpthread from specialising the ASCII arm
        // (chars_ascii -25% -> 0%). The step folds what the assume
        // dominates, then drops the branch. `PLIRON_UNREACH_EARLY=1`.
        // `vrp0` first: the ranges read an assume edge like any other
        // dominating branch, so facts the assume only implies fold too
        // (`assume(i < N)` and `i != 0` decide the check on `i - 1`).
        // Both steps only run in functions that have such a trap.
        step("vrp0", "vrp", Gate::All(&[Gate::Flag(FlagId::Unreach), Gate::OptIn("PLIRON_UNREACH_EARLY")]), s_vrp0)
            .needs(shape::BLOCKS2),
        step("unreach0", "", Gate::All(&[Gate::Flag(FlagId::Unreach), Gate::OptIn("PLIRON_UNREACH_EARLY")]), s_unreach0)
            .needs(shape::BLOCKS2),
        // rustc's load ranges and no-wrap flags (`PLIRON_VFACTS=1`,
        // `crate::vfacts`) name values of the function as lowered:
        // `loadfwd` rebuilds a narrow load and its extension as one new
        // value and the egraph rewrites `x + 1 == 0` as `x == -1`, so the
        // ranges read them here, before anything rebuilds those values.
        step("vrpf", "vrp", Gate::OptIn("PLIRON_VFACTS"), s_vrpf),
        // Straight-line `jump` pairs merge first, so jumpthread sees a
        // param block and the `brif` it feeds as one (see `mergejump`).
        step("mergejump", "mergejump", Gate::OptIn("PLIRON_MERGEJUMP"), s_mergejump).needs(shape::MULTI),
        // Code that can only end in a trap is cold before anything copies
        // it (`PLIRON_COLDMARK=1`, see `coldmark`).
        step("coldmark", "coldmark", Gate::OptIn("PLIRON_COLDMARK"), s_coldmark).needs(shape::MULTI),
        Step {
            name: "jumpthread",
            bisect: Some("jumpthread"),
            stat: "",
            verify: true,
            mutates: true,
            // Needs at least one of: an edge (threading/chains/bypass), a
            // non-entry param (`deadp` cleans unreachable param'd blocks),
            // or an `icmp` (`fold_null_tests` — the only sub-phase that can
            // fire on a lone straightline block). Finer sub-phase guards
            // live inside `jumpthread::run`.
            cached: true,
            shape: 0,
            any: shape::MULTI | shape::BPARAM | shape::TESTC,
            creates: shape::CREATED,
            gate: JT,
            run: s_jumpthread,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        cstep(
            "constbr",
            "constbr",
            Gate::All(&[JT, Gate::Env("PLIRON_CONSTBR")]),
            s_constbr,
        )
        .needs(shape::CONDBR),
        Step {
            name: "unroll",
            bisect: Some("unroll"),
            stat: "",
            verify: true,
            mutates: true,
            cached: true,
            shape: shape::LOOPS,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::All(&[JT, Gate::Env("PLIRON_UNROLL")]),
            run: s_unroll,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        step("bunroll", "bunroll", Gate::Env("PLIRON_BUNROLL"), s_bunroll).needs(shape::LOOPS),
        step("unreach", "", Gate::Flag(FlagId::Unreach), s_unreach).needs(shape::BLOCKS2),
        Step {
            name: "clifpeep",
            bisect: Some("clifpeep"),
            stat: "",
            verify: false,
            mutates: true,
            cached: true,
            shape: 0,
            any: 0,
            // `memcpy`/`memset` folding emits libcalls — CALL can appear.
            creates: u32::MAX & !shape::I128,
            gate: Gate::Flag(FlagId::Peep),
            run: s_clifpeep,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // Repeated leaves of an xor tree cancel (SipHash's last round:
        // `v0` occurs twice in `v0 ^ v1 ^ v2 ^ (rotl(v3, 21) ^ v0)`).
        step("xorcancel", "xorcancel", Gate::OptIn("PLIRON_XORCANCEL"), s_xorcancel),
        step("tailmerge", "", Gate::Flag(FlagId::Tailmerge), s_tailmerge).needs(shape::BLOCKS2),
        step("taildup", "", Gate::Flag(FlagId::Taildup), s_taildup).needs(shape::BLOCKS2),
        step("tailrec", "tailrec", Gate::Flag(FlagId::Tailrec), s_tailrec).needs(shape::CALL),
        step("slotconst", "slotconst", Gate::OptIn("PLIRON_SLOTCONST"), s_slotconst)
            .needs(shape::SLOT | shape::STORE | shape::LOAD),
        Step {
            name: "loadfwd",
            bisect: Some("loadfwd"),
            stat: "",
            verify: true,
            mutates: true,
            cached: true,
            // The `remove_dead_insts` cleanup in `s_loadfwd` can fire on
            // any function, so no step-level gate; the `loadfwd` dataflow
            // and dead-store sweep are LOAD/STORE-gated inside instead.
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Flag(FlagId::Loadfwd),
            run: s_loadfwd,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // Early dead copy-of-uninit removal (`PLIRON_UNINITCOPY_EARLY=1`,
        // opt-in): erase `store(load(uninit_slot), dst)` before `slotprom`
        // promotes unwritten slot slices into live loop-carried `iconst 0`
        // block params (Rust async coroutine temporaries).
        step(
            "uninitcopy0",
            "uninitcopy",
            Gate::OptIn("PLIRON_UNINITCOPY_EARLY"),
            s_uninitcopy,
        )
        .needs(shape::SLOT),
        // Stack-slot SSA promotion before the loop passes so the promoted
        // fields are loop-carried SSA values indvars/licm/bcheck can see.
        step(
            "slotprom",
            "slotprom",
            Gate::Env("PLIRON_SLOTPROM"),
            s_slotprom,
        )
        .needs(shape::MEM)
        .creates_all(),
        cstep("dse", "dse", Gate::Flag(FlagId::Dse), s_dse).needs(shape::STORE),
        step("i128id", "i128id", Gate::OptIn("PLIRON_I128ID"), s_i128id).needs(shape::I128),
        step("wide128", "wide128", Gate::Env("PLIRON_WIDE128"), s_wide128).needs(shape::I128),
        step(
            "clif_constload",
            "clif_constload",
            Gate::OptIn("PLIRON_CLIF_CONSTLOAD"),
            s_clif_constload,
        )
        .needs(shape::MEM),
        Step {
            name: "egraph",
            bisect: Some("egraph"),
            stat: "",
            verify: false,
            mutates: true,
            cached: true,
            shape: 0,
            any: 0,
            // Rewrite-by-reconstruction can emit inst kinds the input
            // lacked.
            creates: u32::MAX & !shape::I128,
            gate: Gate::Env("PLIRON_EGRAPH"),
            run: s_egraph,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // The first tailrec visit predates loadfwd/slotprom/egraph, which
        // expose the direct recursive-arm return by merging the base-case
        // join and leave only no-op bitcasts around the accumulator.
        step("tailrec2", "tailrec", Gate::Flag(FlagId::Tailrec), s_tailrec).needs(shape::CALL),
        // Trips that loadfwd/egraph just made constant (`s_unroll2`).
        Step {
            name: "unroll2",
            bisect: Some("unroll"),
            stat: "",
            verify: true,
            mutates: true,
            cached: true,
            shape: shape::LOOPS,
            any: 0,
            creates: u32::MAX & !shape::I128,
            gate: Gate::All(&[JT, Gate::Env("PLIRON_UNROLL"), Gate::OptIn("PLIRON_UNROLL2")]),
            run: s_unroll2,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // `prev` seed materialization emits loads.
        // Run before `indvars`/`licm`, which otherwise pipeline `x << 1` in
        // `clz` loops into chained `imul 2` block params.
        step(
            "ctzclzloop",
            "ctzclzloop",
            Gate::Env("PLIRON_CTZCLZ_LOOP"),
            s_ctzclzloop,
        )
        .needs(shape::LOOPS),
        cstep("indvars", "indvars", Gate::Flag(FlagId::Indvars), s_indvars)
            .needs(shape::LOOPS)
            .creates_all(),
        step(
            "ldrot",
            "ldrot",
            Gate::All(&[Gate::Flag(FlagId::Indvars), Gate::Env("PLIRON_LDROT")]),
            s_ldrot,
        )
        .needs(shape::LOOPS | shape::MEM),
        // A `br_table` of at most 64 entries and three destinations as bit
        // tests (LLVM's bit test clusters). Ahead of licm, which hoists the
        // masks out of a byte loop. Opt-in: `PLIRON_BRBITS=1`.
        step("brbits", "brbits", Gate::OptIn("PLIRON_BRBITS"), s_brbits),
        // Sparse grouped destinations as equality/range/bitmask tests (the
        // lexer-switch shape). Same pre-licm position: the case sets still
        // share destinations here, before edge duplication. Opt-in.
        step("switchadapt", "switchadapt", Gate::Env("PLIRON_SWITCHADAPT"), s_switchadapt)
            .needs(shape::SWITCH),
        step("licm", "licm", Gate::Flag(FlagId::Licm), s_licm)
            .needs(shape::LOOPS)
            .creates_all(),
        step("revnorm", "revnorm", Gate::Env("PLIRON_REVNORM"), s_revnorm).needs(shape::LOOPS),
        // Multi-exit affine loops get a counted pre-loop of umin(trips)
        // iterations, which loopidiom/loopvec can then take.
        // zip's if-converted `Option` joins (`PLIRON_SELKNOWN_IMPL=1`,
        // opt-in) ahead of `mintrip`: once a `chunks_exact` chunk's length
        // is the constant it is, its bounds checks are not exits to count.
        step("selknown0", "edgeknown", Gate::OptIn("PLIRON_SELKNOWN_IMPL"), s_selknown).needs(shape::CONDBR),
        step("mintrip", "mintrip", Gate::Env("PLIRON_MINTRIP"), s_mintrip).needs(shape::LOOPS),
        step(
            "loopidiom",
            "idiom",
            Gate::Flag(FlagId::Loopidiom),
            s_loopidiom,
        )
        .needs(shape::LOOPS | shape::MEM)
        // `memset`/`memcpy` idiom recognition emits libcalls.
        .creates_all(),
        step("lowbit", "lowbit", Gate::Env("PLIRON_LOWBIT"), s_lowbit)
            .needs(shape::LOOPS | shape::DIVREM),
        step(
            "popcntloop",
            "popcntloop",
            Gate::Env("PLIRON_POPCNT_LOOP"),
            s_popcntloop,
        )
        .needs(shape::LOOPS),
        step(
            "popcntswar",
            "popcntswar",
            Gate::Env("PLIRON_POPCNT_SWAR"),
            s_popcntswar,
        )
        .needs(shape::ICONST),
        // `rangefold` ahead of `ifconv2` (opt-in): `char::is_alphabetic`'s
        // `'a'..='z' | 'A'..='Z'` is still the four-branch chain with one
        // hit and one miss edge here; `ifconv2` turns the second interval
        // into a `select`, after which the late round cannot merge the
        // pair. The merged `(c | 32) - 97 u< 26` is one branch a letter
        // (`chars_alpha`: Apple cores retire two conditional branches a
        // cycle, and the chain was four per byte).
        step("rangefold0", "rangefold", Gate::OptIn("PLIRON_RANGEFOLD_EARLY"), s_rangefold0)
            .needs(shape::CONDBR),
        cstep(
            "ifconv2",
            "ifconv2",
            Gate::All(&[Gate::Flag(FlagId::Loopvec), Gate::Env("PLIRON_IFCONV2")]),
            s_ifconv2,
        )
        // `ifconv` needs the diamond (CONDBR+JUMP — checked inside); `cparm`
        // runs `webmerge` (BPARAM) + a brif const-sweep (CONDBR).
        .needs_any(shape::CONDBR | shape::BPARAM),
        // Constant-length memcmp inline: the slice-length test pins the
        // length by now (`ifconv2`'s const sweep); `loadfwd2`/`dse2`
        // later forward and drop a stack slot holding the compared bytes
        // (`ends_with(char)`).
        // A done-flag that slotprom/loadfwd turned into a constant block
        // parameter (`take_while`, `zip(..).take_while(..)`) still sits in
        // a merge block the first jumpthread saw as memory; threading it
        // leaves a plain multi-exit loop for loopvec's early exits.
        step("jtvec", "threaded", Gate::All(&[JT, Gate::OptIn("PLIRON_JTVEC")]), s_jtround)
            .needs(shape::LOOPS | shape::BPARAM),
        // The niche fold ahead of `selknown`/`bcheck`: see `s_nfold0` (which
        // reads `PLIRON_NFOLD_EARLY`/`_A64`; this gate is the `=0` switch).
        step("nfold0", "niche", Gate::Env("PLIRON_NFOLD_EARLY"), s_nfold0).needs(shape::CONDBR),
        step("selknown", "edgeknown", Gate::Env("PLIRON_SELKNOWN"), s_selknown).needs(shape::CONDBR),
        // `PLIRON_SELKNOWN_VEC` (opt-in): the exits `selknown` just made
        // affine (`zip(..).take(n)`'s two counters) get `mintrip`'s counted
        // pre-loop, which loopvec can take.
        step("mintrip2", "mintrip", Gate::OptIn("PLIRON_SELKNOWN_VEC"), s_mintrip2).needs(shape::LOOPS),
        step("memcmpk", "memcmpk", Gate::Env("PLIRON_MEMCMPK"), s_memcmpk).needs(shape::CALL),
        cstep("loopversion", "loopversion", Gate::OptIn("PLIRON_LOOPVERSION"), s_loopversion)
            .needs(shape::LOOPS | shape::CONDBR | shape::MEM),
        cstep("mutxfold", "mutxfold", Gate::Env("PLIRON_MUTX_FOLD"), s_mutxfold).needs(shape::CONDBR),
        cstep(
            "unswitch",
            "unswitch",
            Gate::Env("PLIRON_UNSWITCH"),
            s_unswitch,
        )
        .needs(shape::LOOPS),
        // Fold dominating-edge bounds checks (e.g. `slice::reverse`'s
        // `(n - 1) - i < n` under `i < n`) before `bcheck` clones the loop
        // and emits an `i128` preheader guard around them.
        cstep("celim0", "celim", Gate::OptIn("PLIRON_CELIM_PRE_BCHECK"), s_celim)
            .needs(shape::CONDBR),
        cstep("bcheck", "bcheck", Gate::Flag(FlagId::Bcheck), s_bcheck).needs(shape::CONDBR),
        // loopidiom again, ahead of loopvec: the first run bails on a fill
        // loop that still passes its invariant base and end around the back
        // edge ("loop def in edge arg"); `cparm` has dropped those params by
        // now. `vec![None; n]` of a non-`IsZero` type (regex-automata's
        // `create_captures`) was vectorized as a 512-byte store loop with
        // tails, where LLVM emits a `memset` (or `__rust_alloc_zeroed`).
        step(
            "loopidiom2",
            "idiom",
            Gate::All(&[Gate::Flag(FlagId::Loopidiom), Gate::OptIn("PLIRON_IDIOM2")]),
            s_loopidiom,
        )
        .needs(shape::LOOPS | shape::MEM)
        .creates_all(),
        // `x / k` / `x % k` → magic-multiply + shift sequences. The div/rem
        // ops are `can_trap` side effects to loopvec, so expanding here is
        // what lets a `x % 3 != 0` filter predicate vectorize at all — and
        // the ~5-instr sequence beats a hardware `sdiv` in scalar code too.
        step(
            "divconst",
            "divconst",
            Gate::Env("PLIRON_DIVCONST"),
            s_divconst,
        )
        .needs(shape::DIVREM),
        // `PLIRON_VEC_NNTHREAD` (opt-in): a bare `brif` block that re-tests
        // a condition its predecessor's branch decided (a zip's join, emptied
        // by licm) is a second exit loopvec cannot take.
        step("vecprep", "", Gate::OptIn("PLIRON_VEC_NNTHREAD"), s_vecprep).needs(shape::LOOPS),
        cstep("loopvec", "loopvec", Gate::Flag(FlagId::Loopvec), s_loopvec)
            .needs(shape::LOOPS)
            .creates_all(),
        cstep("slp", "slp", Gate::Flag(FlagId::Slp), s_slp)
            .needs(shape::SLP)
            .creates_all(),
        // bcheck's per-loop version guards sit at the inner loop's entry —
        // their len/min/carry parts are invariant in every enclosing loop
        // but the only licm already ran. matmul's guard re-evaluates
        // `min(n-1, len)` and the offset chain ~n² times; hoist it.
        step("licm2", "licm", Gate::Flag(FlagId::Licm), s_licm)
            .needs(shape::LOOPS)
            .creates_all(),
        step("switchmap", "", Gate::Env("PLIRON_SWITCHMAP"), s_switchmap).needs(shape::SWITCH),
        Step {
            name: "constbr2",
            bisect: Some("constbr"),
            stat: "",
            verify: true,
            mutates: true,
            cached: false,
            shape: shape::CONDBR,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::OptIn("PLIRON_CONSTBR"),
            run: s_constbr2,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        cstep(
            "loopdel",
            "loopdel",
            Gate::All(&[JT, Gate::Env("PLIRON_LOOPDEL")]),
            s_loopdel,
        )
        // `fold_inc_overflow` needs only a `brif`; loop deletion needs
        // the back edge.
        .needs_any(shape::LOOPS | shape::CONDBR),
        // Again ahead of the loop duplicators: blocks cloned since the first
        // run do not always carry the mark.
        step("coldmark2", "coldmark", Gate::OptIn("PLIRON_COLDMARK"), s_coldmark).needs(shape::LOOPS),
        cstep("looprot", "", Gate::Env("PLIRON_LOOPROT"), s_looprot).needs(shape::LOOPS),
        // Post-rotation dead-loop idioms (`PLIRON_LOOPDEL`): `looprot`
        // produces the post-tested single-latch shape `plan_dead` folds —
        // memory-carried countdowns like montgomery's `*p = --i`, which
        // punroll would otherwise peel into per-copy dispatch chains.
        step(
            "loopdel",
            "idiom",
            Gate::OptIn("PLIRON_LOOPDEL"),
            s_loopidiom,
        )
        .needs(shape::LOOPS | shape::MEM)
        .creates_all(),
        // `brif c` args that are `select c, a, b`: `a`/`b` per edge (the
        // TrustedRandomAccess zip's if-converted index update becomes
        // affine before the IV passes below).
        step("brifsel", "brifsel", Gate::Env("PLIRON_BRIFSEL"), s_brifsel).needs(shape::CONDBR),
        // Lockstep pointer IVs (`zip`/slice `cmp`/`eq`): one exit test.
        step("zipiv", "zipiv", Gate::OptIn("PLIRON_ZIPIV"), s_zipiv).needs(shape::LOOPS),
        // Re-time rotated loops that test the pre-increment IV so the latch
        // tests `iadd p, s` directly — drops the backedge register copy.
        step("ivalign", "ivalign", Gate::Env("PLIRON_IVALIGN"), s_ivalign).needs(shape::LOOPS),
        // Byte-set scans over a constant table: 16 bytes per step (before
        // punroll, which would unroll the scalar scan instead).
        step("bytescan", "", Gate::Env("PLIRON_BYTESCAN"), s_bytescan).needs(shape::LOOPS),
        // Scalar unroll of linear counted loops (e.g. ordered float
        // reductions that can't vectorize): K bodies per branch.
        cstep(
            "punroll",
            "punroll",
            Gate::All(&[JT, Gate::Env("PLIRON_PUNROLL")]),
            s_punroll,
        )
        .needs(shape::LOOPS),
        // punroll clones whole blocks, including in-header insts an earlier
        // hoist could not move (e.g. bcheck's versioned loop header: the
        // thread-base chain is cloned K times into the unrolled group and
        // would recompute per iteration).
        step("licm3", "", Gate::Flag(FlagId::Licm), s_licm3)
            .needs(shape::LOOPS)
            .creates_all(),
        // Merge identical constants across dominated blocks — unroll/clone
        // passes stamp fresh `iconst`s per copy, and each one is a `mov`
        // downstream instead of a shared register (or `wzr`).
        step(
            "constdedup",
            "constdedup",
            Gate::Env("PLIRON_CSTDEDUP"),
            s_constdedup,
        )
        .needs(shape::ICONST),
        Step {
            name: "frozen_loads",
            bisect: None,
            stat: "",
            verify: false,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Always,
            run: s_frozen_loads,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        cstep(
            "sublea",
            "sublea",
            Gate::All(&[Gate::Flag(FlagId::Peep), Gate::Env("PLIRON_SUBLEA")]),
            s_sublea,
        ),
        Step {
            name: "commute",
            bisect: Some("commute"),
            stat: "commute",
            verify: false,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::All(&[Gate::Flag(FlagId::Peep), Gate::Env("PLIRON_COMMUTE")]),
            run: s_commute,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        Step {
            name: "wide_minmax",
            bisect: None,
            stat: "",
            verify: false,
            mutates: true,
            cached: false,
            shape: shape::I128,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Always,
            run: s_wide_minmax,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        Step {
            name: "coldarg",
            bisect: Some("coldarg"),
            stat: "coldarg",
            verify: false,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_COLDARG"),
            run: s_coldarg,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        step("fuse", "fuse", Gate::Env("PLIRON_FUSE"), s_fuse).needs(shape::MULTI),
        // `PLIRON_SLP_REC` (default on for aarch64 since 2026-12-23, `=0`
        // off, `=1` any target): SLP across the lanes of a loop recurrence
        // (png's Paeth unfilter), while the body is one block and the rows
        // are still separate induction pointers.
        step("slprec", "slprec", Gate::Env("PLIRON_SLP_REC"), s_slprec),
        // `PLIRON_RECASSOC` (default on for aarch64 since 2026-12-25 as
        // `PLIRON_RECASSOC_A64`; `=1` any target, `=0` off): add/sub trees in a small loop that
        // carries a vector take the carried value last (`recassoc.rs`).
        step("recassoc", "recassoc", Gate::Env("PLIRON_RECASSOC"), s_recassoc),
        cstep("edgefwd", "edgefwd", Gate::Env("PLIRON_EDGEFWD"), s_edgefwd)
            .needs_any(shape::MULTI | shape::BLOCKS2),
        step("foldf", "foldf", Gate::Env("PLIRON_FOLDF"), s_foldf).needs(shape::JUMP),
        step("pushin", "pushin", Gate::OptIn("PLIRON_PUSHIN"), s_pushin)
            .needs(shape::CONDBR),
        // Value-range propagation (ranges.rs) ahead of celim, which it subsumes in part.
        step("vrp", "vrp", Gate::Env("PLIRON_VRP"), s_vrp),
        step("subxor", "subxor", Gate::OptIn("PLIRON_SUBXOR"), s_subxor),
        cstep("celim", "celim", Gate::Env("PLIRON_CELIM"), s_celim).needs(shape::CONDBR),
        cstep(
            "ivrefold",
            "ivrefold",
            Gate::Env("PLIRON_IVREFOLD"),
            s_ivrefold,
        )
        .needs(shape::LOOPS),
        cstep("deadrec", "deadrec", Gate::Env("PLIRON_DEADREC"), s_deadrec).needs(shape::LOOPS),
        cstep("lcse", "lcse", Gate::Env("PLIRON_LCSE"), s_lcse),
        cstep("dgvn", "dgvn", Gate::Env("PLIRON_DGVN"), s_dgvn),
        cstep(
            "sameargs",
            "sameargs",
            Gate::Env("PLIRON_SAMEARG"),
            s_sameargs,
        )
        // The `webmerge` loop needs a block param; the `const_sweep` tail
        // only needs an `iconst` to fold through.
        .needs_any(shape::BPARAM | shape::ICONST),
        // `load (select)` speculation once the compare-exchange diamonds
        // are selects (fuse/sameargs ran) — early enough that loadfwd2 can
        // forward the network's own stores into the fresh arm loads.
        step("loadsel", "loadsel", Gate::Env("PLIRON_LDSEL"), s_loadsel).needs(shape::LOAD),
        step(
            "loadfwd2",
            "loadfwd2",
            Gate::Flag(FlagId::Loadfwd),
            s_loadfwd2,
        )
        .needs(shape::LOAD),
        // `memcmpk` again once the late cleanups (`ivrefold`'s param folds,
        // `dgvn`, `loadfwd2`) made a length constant that was still a loop
        // header parameter at the first run: ruzstd's `mismatch_chunks::<8>`
        // passes `select(c, 8, len)` around its chunk loop, so the call kept
        // `memcmp(p, q, 8)`. Opt-in (`PLIRON_MEMCMPK_LATE=1`).
        step(
            "memcmpk2",
            "memcmpk",
            Gate::All(&[Gate::Env("PLIRON_MEMCMPK"), Gate::OptIn("PLIRON_MEMCMPK_LATE")]),
            s_memcmpk,
        )
        .needs(shape::CALL),
        step("mask01", "mask01", Gate::Env("PLIRON_MASK01"), s_mask01)
            .effects(effect::VALUE),
        cstep(
            "edgespec",
            "edgespec",
            Gate::Env("PLIRON_EDGESPEC"),
            s_edgespec,
        )
        // Plans need a `jump`/`brif` predecessor: pure-`jump` forwarder
        // chains resolve too, not just conditional dispatches.
        .needs_any(shape::JUMP | shape::CONDBR | shape::BPARAM | shape::EPARAM),
        cstep("bittab", "bittab", Gate::Env("PLIRON_BITTAB"), s_bittab).needs(shape::CONDBR),
        // Const-only CondBr→join Err/None tails → cold (before coldedges).
        step(
            "errcold",
            "errcold",
            Gate::OptIn("PLIRON_ERRCOLD"),
            s_errcold,
        )
        .needs(shape::CONDBR),
        step(
            "coldedge",
            "coldedge",
            Gate::Env("PLIRON_COLDEDGE"),
            s_coldedge,
        ),
        cstep("dse2", "dse2", Gate::Env("PLIRON_DSE2"), s_dse2).needs(shape::STORE),
        step("vecslot", "vecslot", Gate::Env("PLIRON_VECSLOT"), s_vecslot)
            .needs(shape::SLOT | shape::LOAD | shape::STORE),
        // Late value numbering: the edge transforms and vecslot leave
        // identical insts in one block; also drives the mem-offset and
        // neg folds on late-introduced addressing.
        Step {
            name: "lcse2",
            bisect: Some("lcse"),
            stat: "lcse",
            verify: true,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_LCSE"),
            run: s_lcse,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        step("uload32", "uload32", Gate::Env("PLIRON_ULOAD32"), s_uload32).needs(shape::LOAD),
        // `icmp p, K` count latches become `icmp p+s, K+s` — the test folds
        // into the already-computed step value (one-register `add;cmp;jcc`)
        // and leaves boundcmp's post-inc shape behind.
        step("postinc", "postinc", Gate::Env("PLIRON_POSTINC"), s_postinc).needs(shape::LOOPS),
        step("boundcmp", "boundcmp", Gate::Env("PLIRON_BCMP"), s_boundcmp).needs(shape::LOOPS),
        step("selfarg", "selfarg", Gate::Env("PLIRON_SELFARG"), s_selfarg)
            .needs(shape::BPARAM),
        step("brchain", "brchain", Gate::Env("PLIRON_BRCHAIN"), s_brchain).needs(shape::SWITCH),
        // Sink `splat(const)` defs into their use blocks: a cross-region live
        // splat becomes a spill reload per loop iteration; a local one is a
        // single `movi`/`dup` at the use.
        step("splink", "splink", Gate::Env("PLIRON_SPLINK"), s_splink)
            .needs(shape::BLOCKS2)
            .effects(effect::VALUE),
        // Flag-merge brif blocks (a bool merged through a param, then tested)
        // only settle after edgespec/celim — dup them onto const edges here too.
        step("taildup2", "", Gate::Flag(FlagId::Taildup), s_taildup).needs(shape::BLOCKS2),
        // Late dispatch-block duplication + edge re-spec: collapses the
        // `select -> ireduce -> icmp -> brif` dispatch tail onto a direct brif
        // on the flag (tokenize's block388/block859 discriminant chain —
        // only pays off once jtround can repair multi-pred targets, so this
        // sits right before the looping jtround).
        // Everything inside needs an edge: `merge_chains` a `jump` chain,
        // the dispatch/brif work a conditional (guarded per-phase inside
        // for the CONDBR-less case the old gate used to skip wholesale).
        // `Ordering` tests on a join param: value-set folds (`== -2` None
        // niche on a {-1,0,1} value) and compares pushed into the edges,
        // where selord collapses `(a <=> b) < 0` to `a <u b`. Before
        // jtround so the edge constants thread.
        step("cmp3", "cmp3", Gate::OptIn("PLIRON_CMP3"), s_cmp3).needs(shape::TESTC),
        step("mergechain", "", Gate::Env("PLIRON_LATESPEC"), s_mergechain).needs(shape::MULTI),
        cstep("slp2", "slp", Gate::Flag(FlagId::Slp), s_slp2)
            .needs(shape::SLP)
            .creates_all(),
        // Short-circuit `&&`/`||` block pairs collapse to one `brif` on
        // `band`/`bor` of the conditions — the flag-chained form aarch64
        // `ccmp` lowering consumes. Before jtround so the merged band
        // threads and any residue cleans up.
        step("foldcommon", "foldcommon", Gate::OptIn("PLIRON_FOLDCOMMON"), s_foldcommon)
            .needs(shape::MULTI | shape::CONDBR),
        // Select-chain folds `clifpeep` missed while the arms still sat
        // behind block params that mergechain just merged (eqbug).
        step("selchain", "", Gate::OptIn("PLIRON_SELCHAIN"), s_selchain),
        // Post-`brchain`/`taildup2`/`mergechain` VRP sweep (`PLIRON_VRP_LATE=1`):
        // duplicated `match` default tails (e.g. `write_toml_value`'s
        // `byte < 0x20` under `byte >= 0x22`) only gain single dominating
        // bounds after `taildup2`; folding both the `icmp` and its `brif`
        // before `jtround`/`brthread`/`eqtree` lets the late threading
        // cascade collapse the CFG.
        step("vrp_late", "vrp", Gate::OptIn("PLIRON_VRP_LATE"), s_vrp_late).needs(shape::CONDBR),
        step(
            "jtround",
            "threaded",
            Gate::Env("PLIRON_JTROUND"),
            s_jtround,
        )
        .needs(shape::CONDBR),
        // Variant re-tests in `a == X || a == Y` chains over an enum (bare
        // `brif v` blocks appear from `bcheck` on). Before bittab2, which
        // may then see one membership chain. Opt-in.
        step("brthread", "", Gate::OptIn("PLIRON_BRTHREAD"), s_brthread).needs(shape::CONDBR),
        // `Option<u8>` consumed then matched, the position stored in the
        // merge (lol_html's `consume_ch`). Opt-in.
        step("mergethread", "", Gate::OptIn("PLIRON_MERGETHREAD"), s_mergethread).needs(shape::CONDBR),
        // Membership trees the late threading assembled (serde_json's
        // whitespace skip `x - 9 in {0, 1, 4, 23}` only becomes one chain
        // after brchain/mergechain/jtround).
        cstep("bittab2", "bittab", Gate::Env("PLIRON_BITTAB2"), s_bittab).needs(shape::CONDBR),
        // Equality chains against six or more sparse constants (after
        // bittab2 took the small-window ones) become a balanced search
        // tree, as LLVM lowers a sparse switch (`PLIRON_EQTREE=1`).
        step("eqtree", "eqtree", Gate::OptIn("PLIRON_EQTREE"), s_eqtree).needs(shape::CONDBR),
        // Loops the late threading simplified (an `Option` niche test
        // folded away) can rotate now: top test + `jump` back becomes one
        // bottom `brif`.
        // `p' = B + s*i` with `i' = i + 1` and a matching entry: `p + s`
        // (late: the loop must be rotated and its addresses simplified).
        step("ivptr", "ivptr", Gate::Env("PLIRON_IVPTR"), s_ivptr).needs(shape::LOOPS),
        // An index left only as a trip counter (after `ivptr`) counts
        // down to zero: `sub; cbnz` instead of `add; cmp; b.ne`.
        step("ivdown", "ivdown", Gate::Env("PLIRON_IVDOWN"), s_ivdown).needs(shape::LOOPS),
        // Sink stores to local `explicit_slot`s into their cold single-pred
        // panic block before `slotmerge` merges disjoint panic slots
        // (`PLIRON_COLDSTORE_EARLY=1`, opt-in).
        step("coldstore0", "coldstore", Gate::Env("PLIRON_COLDSTORE_EARLY"), s_coldstore)
            .needs(shape::SLOT | shape::STORE | shape::CONDBR),
        step("uninitcopy", "uninitcopy", Gate::OptIn("PLIRON_UNINITCOPY"), s_uninitcopy)
            .needs(shape::SLOT),
        cstep("slotmerge", "", Gate::Env("PLIRON_SLOTMERGE"), s_slotmerge).needs(shape::SLOT),
        step("memcall", "memcall", Gate::Env("PLIRON_MEMCALL"), s_memcall).needs(shape::CALL),
        // Xor constants under a constant mask that only reads bits the
        // constant sets (or clears) become `bnot`/the value (SWAR scans);
        // the compile-time egraph then factors the shared operand.
        step("demand", "demand", Gate::Env("PLIRON_DEMAND"), s_demand),
        // Fold constants any earlier pass left behind — late value folds
        // (dgvn/sameargs) can materialize `iconst`s under `ineg`/`ushr`/
        // `ishl` chains the early clifpeep round never saw (matmul's
        // `((-(-216))>>3)<<6` vector-trip bound recomputed per iteration).
        step("csweep2", "", Gate::Env("PLIRON_CSWEEP2"), s_csweep2).needs(shape::ICONST),
        // `jtround`/`mergechain` threading leaves `isub(isub e,a),(isub e,b)`
        // telescopes on the new edges (`end-front` vs `end-ptr'` lengths —
        // the token-len recomputes in tokenize's block303). lcse2 already
        // ran, so one more local pass here.
        Step {
            name: "lcse3",
            bisect: Some("lcse"),
            stat: "lcse",
            verify: true,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_LCSE"),
            run: s_lcse,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // Late uniform-param drop: mergechain/jtround retarget edges past
        // shared join blocks, and the remaining edges often agree on an
        // arg that was non-uniform when sameargs first ran (chars_alpha's
        // Option<char> flag: exits retargeted away, all survivors pass 1).
        step(
            "sameargs2",
            "sameargs",
            Gate::All(&[Gate::Env("PLIRON_SAMEARG"), Gate::Env("PLIRON_SAMEARG2")]),
            s_sameargs,
        )
        // The `webmerge` loop needs a block param; the `const_sweep` tail
        // only needs an `iconst` to fold through.
        .needs_any(shape::BPARAM | shape::ICONST),
        // (The old `arghoist` position was a second webmerge call right
        // after sameargs2's fixpoint — webmerge now hoists same-shape edge
        // args via phase-B `P`-keys, so nothing was left for it.)
        // Every candidate is a use-chain rooted at an existing block
        // param — `run` skips param-less blocks outright.
        step(
            "paramsink",
            "paramsink",
            Gate::Env("PLIRON_PARAMSINK"),
            s_paramsink,
        )
        .needs(shape::BPARAM),
        // paramsink re-bases count latches to `icmp p, K` — re-point the
        // test at the `p + s` edge arg so the latch lowers to `add;cmp;jcc`
        // on one register.
        step(
            "postinc2",
            "postinc",
            Gate::Env("PLIRON_POSTINC"),
            s_postinc,
        )
        .needs(shape::LOOPS),
        // Second ivalign slot: paramsink is what re-times loop params into
        // the `icmp p, bound` / `iadd p, s` backedge shape (sieve's marking
        // loop), so the pattern rarely exists at the post-looprot position.
        // postinc covers only constant bounds — a runtime bound needs the
        // edge retiming.
        step(
            "ivalign2",
            "ivalign",
            Gate::Env("PLIRON_IVALIGN"),
            s_ivalign,
        )
        .needs(shape::LOOPS),
        // Literal `base + arg_iv*K` backedge args indvars seeded while
        // the loop was multi-block — collapsed latches can forward
        // `p + s*K` instead.
        step(
            "ivretro",
            "ivretro",
            Gate::Env("PLIRON_IVRETRO"),
            s_ivretro,
        )
        .needs(shape::LOOPS),
        // `p + d == e` exit tests with `d`, `e` invariant: `p == e - d`.
        // After ivretro, which rewrites a second IV as `p + d`.
        step("ivcmp", "ivcmp", Gate::Env("PLIRON_IVCMP"), s_ivcmp).needs(shape::LOOPS),
        // Single-compare 2x scalar tail unroll for post-`ivcmp` counted byte loops
        // (`from_iter`'s `to_ascii_lowercase`). Opt-in: `PLIRON_SCALAR_UNROLL2=1`.
        step("scalarunroll2", "scalarunroll2", Gate::OptIn("PLIRON_SCALAR_UNROLL2"), s_scalarunroll2)
            .needs(shape::LOOPS),
        // SCEV-lite consumers: exit-value replacement of a redundant
        // same-step recurrence; then the census (analysis only,
        // `PLIRON_TRACE=pliron::scev`).
        step("ivexit", "ivexit", Gate::OptIn("PLIRON_IVEXIT"), s_ivexit).needs(shape::LOOPS),
        step("scev", "", Gate::OptIn("PLIRON_SCEV"), s_scev).needs(shape::LOOPS),
        // (`relparm`'s symbolic-gap pairs — tokenize's `pos` = `cur - base`
        // — are phase-D relational merges; the later sameargs3/webmerge
        // positions cover anything this extra call found.)
        // `icmp CC (select c,K,x), K` folds to `c`/`!c` when the live arm's
        // compare is provable — a pure fold, so it gets first crack at the
        // niche dispatch; `seltest` below handles the unprovable cases by
        // splitting the branch.
        step("nfold", "niche", Gate::Env("PLIRON_NFOLD"), s_niche),
        step("selargs", "selargs", Gate::Env("PLIRON_SELARGS"), s_selargs),
        // `brif (icmp (select c,K,x), K)` niche dispatch → `brif c` +
        // `icmp x,K` middle block — every edge knows `c`'s side, so the
        // `select c,·,·` args fold to arms and the cmov cluster dies
        // (`Chars::next`/`split_terminator` per-element cost). Runs late:
        // the select form only exists after ifconv/merge retargeting.
        step("seltest", "seltest", Gate::Env("PLIRON_SELTEST"), s_seltest).needs(shape::CONDBR),
        // `(x >= lo) && (x < hi)` merged to `(x - lo) <u w` — select/band
        // scalar forms plus loopvec's `bitselect(masked cmp, cmp, 0)` —
        // after sameargs folds the bounds to `iconst`/`splat(iconst)` the
        // merge becomes one `icmp` per element instead of cmp+cmp+select
        // (or two `pcmpgtd` + mask ops per SIMD group).
        step("rgmerge", "rgmerge", Gate::Env("PLIRON_RGPAIR"), s_rgmerge),
        // Paired unsigned range branch fold (`[lo, hi] U [lo|bit, hi|bit]` ->
        // `((x & !bit) - lo) <=u (hi - lo)`). Opt-in: `PLIRON_ALPHARANGE=1`.
        step("alpharange", "alpharange", Gate::OptIn("PLIRON_ALPHARANGE"), s_alpharange)
            .needs(shape::CONDBR),
        // selargs/seltest resolve the niche selects in edge args, exposing
        // affine relations (`next = cur + 1` cursor pairs) that were opaque
        // to affparm at sameargs2 — one more round drops them, shrinking
        // the per-iteration edge copies in decode loops.
        step(
            "sameargs3",
            "sameargs",
            Gate::All(&[Gate::Env("PLIRON_SAMEARG"), Gate::Env("PLIRON_SAMEARG3")]),
            s_sameargs,
        )
        // The `webmerge` loop needs a block param; the `const_sweep` tail
        // only needs an `iconst` to fold through.
        .needs_any(shape::BPARAM | shape::ICONST),
        // Late dead-param drop: sameargs/paramsink retargeting can close a
        // param-flow cycle that was live at jtround time (tokenize's token
        // (start,end) pair — `count()` discards it, so the four-block
        // carry chain is pure cargo for regalloc).
        Step {
            name: "deadp",
            bisect: Some("deadp"),
            stat: "deadp",
            verify: true,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_DEADP"),
            run: |p, an| {
                let (cfg, _) = an.cfg_dt(&p.clctx.func);
                jumpthread::remove_dead_params(&mut p.clctx.func, cfg)
            },
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        }
        .needs(shape::BPARAM),
        // Phi merge through affine congruence: every in-edge of a param
        // carries the same `root + k` class (`proots::affine_nf` — Ascent),
        // so distinct SSA values that are transposed copies of one carrier
        // still merge. Catches the shapes `taildup`'s per-edge clones and
        // jumpthread's copied `iadd`s leave behind.
        step(
            "webmerge",
            "webmerge",
            Gate::Env("PLIRON_WEBMERGE"),
            s_webmerge,
        )
        .needs(shape::MULTI | shape::BPARAM),
        step("vrp_late2", "vrp", Gate::OptIn("PLIRON_VRP_LATE"), s_vrp_late).needs(shape::CONDBR),
        step("nfold2", "nfold2", Gate::OptIn("PLIRON_NFOLD2"), s_nfold2),
        // A compare on a join's parameter that every incoming edge decides.
        step("joincmp", "", Gate::OptIn("PLIRON_JOINCMP"), s_joincmp).needs(shape::BPARAM),
        // Interval-test chains `[lo,hi) → (x-lo u<w)` and same-width
        // range unions `(x|d)-k_hi u<w` — rustc's char classification
        // (a-z|A-Z) lands as a 4-branch chain; the offset form is one
        // branch each and the union merges the pair, LLVM's `c|0x20`.
        step(
            "rangefold",
            "rangefold",
            Gate::Env("PLIRON_RANGEFOLD"),
            s_rangefold,
        )
        .needs(shape::CONDBR),
        // `icmp cc x, k` folds the bounds decide, round 2: the niche
        // `select`s only collapse to params after sameargs3/webmerge, so
        // `sublea`'s `ovkill` ran while `icmp eq (select c,x,-1), -1` still
        // carried the unbounded arm — `Chars::next`'s `-1` decode check.
        cstep("ovkill2", "ovkill", Gate::Env("PLIRON_OVKILL"), s_ovkill2)
            .needs(shape::TESTC)
            .effects(effect::VALUE | effect::CONST),
        // One-bit compares feeding a `brif` — `byte <u 0x80` (the UTF-8
        // ASCII/continuation test in tokenize/chars_*), `x <s 0` — become
        // `brif (band v, 1<<b)` (targets swapped for the clear-polarity
        // case), which isel fuses into a single `tbnz`/`tbz` on aarch64 and
        // `test`+`jcc` on x64. Runs last: the `icmp` form is canonical for
        // every earlier pass.
        step("sgntest", "sgntest", Gate::Env("PLIRON_SGNTEST"), s_sgntest)
            .needs(shape::CONDBR)
            .effects(effect::VALUE),
        // `uload8` -> `sload8` under byte-transparent uses, then
        // `(x & m) == v` on a sign-extended byte -> one compare
        // (UTF-8 continuation tests `& 0xC0 == 0x80` -> `x <s -64`:
        // `ldrsb`+`cmn` in place of `ldrb`+`and`+`cmp`). Opt-in.
        step("sextload", "sextload", Gate::Env("PLIRON_SEXTLOAD"), s_sextload).needs(shape::MEM),
        // `jump`-edge continuations whose param-bound loads a pred just
        // stored (or_insert's `*v += 1` reading its own `0`) get cloned onto
        // the edge so lcse4 can fold the RMW to a direct store.
        step("memspec", "memspec", Gate::Env("PLIRON_MEMSPEC"), s_memspec)
            .needs(shape::MEM)
            .creates_all(),
        // sameargs3/paramsink substitute edge args into isub uses, leaving
        // `isub (iadd x, k), x` cursor deltas that only now have visible iadd
        // defs (tokenize's per-path byte lengths) — one more local fold.
        Step {
            name: "lcse4",
            bisect: Some("lcse"),
            stat: "lcse",
            verify: true,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_LCSE"),
            run: s_lcse,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // Third DSE: the late edge/jtr cleanup can delete a slot's last
        // readers after `dse2` ran (SipHash's `&key` tail-byte loads —
        // hashmap's per-iteration `x` store dies only once the tail branch
        // structure resolves) — the orphaned store would otherwise reach
        // codegen as a stack write per loop iteration.
        cstep("dse3", "dse3", Gate::Env("PLIRON_DSE3"), s_dse3).needs(shape::STORE),
        // Loop-latch merges (`brif …, tail, …` where `tail` loops back) only
        // shrink under MAX_INSTS after the late folds — clone them last so the
        // loop's hot tail lands on the fallthrough edge instead of a `jmp`
        // per iteration (chars_*/tokenize dispatch).
        step("taildup3", "", Gate::Flag(FlagId::Taildup), s_taildup_scan).needs(shape::BLOCKS2),
        // taildup's per-edge clones leave congruent `iadd`/`isub` args on a
        // shared successor — one more merge round after the last clone step.
        step(
            "webmerge2",
            "webmerge",
            Gate::Env("PLIRON_WEBMERGE"),
            s_webmerge,
        )
        .needs(shape::MULTI | shape::BPARAM),
        // taildup/jtr twin-arm clones (`binary_search`'s two update paths)
        // differ only in operand values — merge into one block with `select`s,
        // turning a data-dependent branch per iteration into `cmov`s.
        cstep("cicm", "cicm", Gate::OptIn("PLIRON_CICM"), s_cicm).needs(shape::CONDBR),
        cstep(
            "armmerge",
            "armmerge",
            Gate::Env("PLIRON_ARMMERGE"),
            s_armmerge,
        )
        .needs(shape::CONDBR),
        // The late jtr/mergechain/taildup rounds stamp a fresh `iconst` per
        // block copy (a `mov #10` before every unrolled `madd` — parse_only);
        // merge them back to the dominating def so one register serves the
        // loop instead of a remat per block.
        step(
            "constdedup2",
            "constdedup",
            Gate::Env("PLIRON_CSTDEDUP"),
            s_constdedup,
        )
        .needs(shape::ICONST),
        // Carried `base + i` pointers whose index step only became
        // visible once the late threading and its sameargs/niche
        // cleanup collapsed the Option-merge params (the zip/enumerate
        // loops after `nullfold2`), then the rotation those loops can
        // take once their niche test is gone: top test + `jump` back
        // becomes one bottom `brif`.
        step("ivrefold2", "ivrefold", Gate::Env("PLIRON_IVREFOLD2"), s_ivrefold).needs(shape::LOOPS),
        step("looprot2", "looprot", Gate::Env("PLIRON_LOOPROT2"), s_looprot).needs(shape::LOOPS),
        step("punroll_rot", "punroll", Gate::OptIn("PLIRON_PUNROLL_ROT"), s_punroll_rot).needs(shape::LOOPS),
        step("bunroll_rel", "bunroll", Gate::OptIn("PLIRON_BUNROLL_REL"), s_bunroll_rel).needs(shape::LOOPS),
        // Two `base[..n].rev()` cursors with the same `n` hit their bases
        // together, so the second end test and its freeze-select are dead
        // (`Big::cmp` inside `format_exact`). After looprot2: that is the
        // shape the walk has once the iterator state is gone. Native was
        // not timed.
        step("revcmp", "revcmp", Gate::OptIn("PLIRON_REVCMP"), s_revcmp).needs(shape::CONDBR),
        // Identical single-entry regions (`write_formatted_parts` inlined
        // three times into `pad_formatted_parts`) share one body. Each
        // entry becomes a jump with a tag for exits that differ. After
        // revcmp so a compare that folded in every copy folds once.
        // Native was not timed.
        step(
            "regionfold",
            "regionfold",
            Gate::OptIn("PLIRON_REGIONFOLD"),
            s_regionfold,
        )
        .needs(shape::BLOCKS2),
        // Loop-invariant header params onto a preheader (no back-edge
        // param webs for regalloc2 to spill around; serde_json's escape scan).
        // After the late rotation: a rotated loop's guard sits on both
        // edges into its header, and the header's own first test of the
        // carried value is then decided (regex `InstPtrs::next`).
        step("edgeknown", "edgeknown", Gate::Env("PLIRON_EDGEKNOWN"), s_edgeknown).needs(shape::MULTI),
        // Late select folding after `looprot2`/`edgeknown` exposed `brif (icmp ne x, 0)`
        // dominating `select x, a, b` (e.g. Rust `StepBy::next`). Opt-in: `PLIRON_SELKNOWN2=1`.
        step("selknown2", "edgeknown", Gate::OptIn("PLIRON_SELKNOWN2"), s_selknown2).needs(shape::CONDBR),
        // Coupled countdown/ascending IV bounds unlocked after `selknown2` turns `StepBy`
        // selects into plain affine recurrences (`rem - 1` + `idx + step`). Opt-in: `PLIRON_VRP_COUPLED_IV=1`.
        step("vrp_coupled", "vrp", Gate::OptIn("PLIRON_VRP_COUPLED_IV"), s_vrp_late).needs(shape::CONDBR),
        // The late refold expressed walked pointers as `base + idx`;
        // their exit tests still compare `base + idx + 1` with `base +
        // len`.
        // What if-conversion turned from a membership tree into a select
        // chain. Late: the branch it left in front has shed its edge
        // arguments by now and can join the set.
        step("selset", "selset", Gate::Env("PLIRON_SELSET"), s_selset).needs(shape::CONDBR),
        step("selxor", "selxor", Gate::Env("PLIRON_SELXOR"), s_selxor)
            .effects(effect::VALUE),
        step("cmpcancel", "cmpcancel", Gate::Env("PLIRON_CMPCANCEL"), s_cmpcancel)
            .effects(effect::VALUE | effect::CONST),
        // `joincmp` again: `cmpcancel` just turned a rotated loop's guard
        // `p + i == p + n` into `i == n`, a compare on the join's parameter
        // that the entry guard and the latch test each decide (a loop that
        // `looprot` rotated around an inner loop's own guard).
        // Default on for aarch64 (`PLIRON_JOINCMP_LATE_A64`); `=1` any target, `=0` off.
        step(
            "joincmp2",
            "",
            Gate::All(&[Gate::OptIn("PLIRON_JOINCMP"), Gate::Env("PLIRON_JOINCMP_LATE")]),
            s_joincmp2,
        )
        .needs(shape::BPARAM),
        step("invparam", "invparam", Gate::OptIn("PLIRON_INVPARAM"), s_invparam).needs(shape::LOOPS),
        // Duplicate-param webs after the preheader chain: invparam's
        // per-level preheaders replicate params, and a pair equal on
        // every edge only becomes visible once the chain settles.
        // Default off (PLIRON_DUPWEB): the corpus scan finds the exact
        // shape almost nowhere hot — measurement instrument first.
        step("dupweb", "dupweb", Gate::OptIn("PLIRON_DUPWEB"), s_dupweb).needs(shape::BPARAM),
        // Error/merge payloads computed in `b` but used only by one
        // `brif` edge's args (parse_only's `ParseIntError` pack on every
        // digit-validity branch) run unconditionally there — sink them
        // onto the edge so the taken path alone pays.
        step(
            "edgesink",
            "edgesink",
            Gate::Env("PLIRON_EDGESINK"),
            s_edgesink,
        )
        // The `brif` sink loop needs CONDBR; `push_to_use_blocks` only
        // needs a second block to push into.
        .needs_any(shape::CONDBR | shape::BLOCKS2),
        // Invariants `licm` hoisted into a preheader that `looprot` then
        // made the zero-trip guard: sink them past the guard's `brif` into
        // the loop side (`PLIRON_GUARDSINK=1`).
        step("guardsink", "guardsink", Gate::OptIn("PLIRON_GUARDSINK"), s_guardsink).needs(shape::CONDBR),
        // A `notrap` load that only one successor's region reads moves
        // to that successor (`PLIRON_LOADSINK=1`): guardsink's walk for
        // loads alone.
        step("loadsink", "loadsink", Gate::OptIn("PLIRON_LOADSINK"), s_loadsink).needs(shape::CONDBR),
        step("loadsink_ret", "loadsink", Gate::Env("PLIRON_LOADSINK_RET"), s_loadsink_ret).needs(shape::CONDBR),
        // `acc + a + b + c` chains rooted at a block param keep only
        // one add on the loop-carried edge; runs late so it sees the
        // final chain shapes.
        step("reassoc", "reassoc", Gate::OptIn("PLIRON_REASSOC"), s_reassoc)
            .needs(shape::BPARAM),
        step("hreassoc", "hreassoc", Gate::OptIn("PLIRON_HREASSOC"), s_hreassoc)
            .effects(effect::VALUE),
        // i64->i32 low-word demotion — after the late folds so their
        // residuals demote too, before coldret so block layout is final.
        // Last, once sameargs/edge folds left the loop-entry arg a plain 0.
        step("mulcarry", "", Gate::OptIn("PLIRON_MULCARRY"), s_mulcarry).needs(shape::LOOPS),
        step("dem64", "dem64", Gate::Env("PLIRON_DEM64"), s_dem64)
            .effects(effect::VALUE),
        // Byte reads forwarded out of a wider copy word load the byte.
        step("ldnarrow", "ldnarrow", Gate::OptIn("PLIRON_LDNARROW"), s_ldnarrow)
            .needs(shape::LOAD),
        // Fold a loop latch's few pure instructions into its predecessor's
        // `brif` so the back edge is one branch (pulldown's escape scan).
        step("latchspec", "latchspec", Gate::Env("PLIRON_LATCHSPEC"), s_latchspec).needs(shape::LOOPS),
        // The pointer-param shape edgesink/latchspec leaves (loop args
        // `iadd base, iv'`) postdates ivrefold2; a third run refolds
        // those slots back onto the index (zip-style loops; Brotli's
        // FindMatchLengthWithLimit -> LLVM's indexed-load loop).
        step("ivrefold3", "ivrefold", Gate::Env("PLIRON_IVREFOLD3"), s_ivrefold).needs(shape::LOOPS),
        // Interleaved `ld; st` copy runs -> `ldp`/`stp`-fusable groups
        // (aarch64): by-value aggregate moves, 4 insns per 16 B before.
        step("copypair", "copypair", Gate::OptIn("PLIRON_COPYPAIR"), s_copypair)
            .needs(shape::STORE),
        // `bor`-tree byte assemblies of consecutive uload8s -> one wide
        // load (LLVM's CombineConsecutiveLoads; Brotli's
        // FindMatchLengthWithLimitMin4 builds u32/u64 compares from
        // 4/8 `ldrb`+`orr` where LLVM emits `ldr w`/`ldur x`).
        step("ldmerge", "ldmerge", Gate::OptIn("PLIRON_LDMERGE"), s_ldmerge),
        Step {
            name: "coldret",
            bisect: Some("coldret"),
            stat: "coldret",
            verify: false,
            mutates: true,
            cached: false,
            // Every candidate is a `brif` arm whose target is a leaf
            // `return` block.
            shape: shape::CONDBR,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Env("PLIRON_COLDRET"),
            run: s_coldret,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::VALUE,
        },
        // A second egraph round after the loop passes (default since 11-04,
        // `PLIRON_EGRAPH2=0` disables): the late sweep's addnorm/icmpk survivors are chains
        // the loop passes create after the first round (`(x + k1) + k2`
        // from ivrefold/looprot param refolds: 3,996 of 5,071 on
        // rust-compression), which the migrated ISLE rules only see
        // here. Measured against the late sweep's counters, size, and
        // the elaborator's placement (docs/codegen-plan.md "Direction").
        // Note (parse_only wasm): egraph2 remats a peeled digit Horner
        // into each `len==k` early-exit (15→45 static `i32.mul`), but
        // skipping it is *slower* (~1.52× vs ~1.46×): the specialized
        // straight-line arms win over the shared branched unroll under
        // V8. LLVM's 7-mul shared form is still the target.
        // A second range pass over what the late steps built: `cmp3`,
        // `niche` and the select folds leave tests like `(gt + 2) & 255
        // == lt` on two 0/1 values (an `Ordering` re-tested for
        // `Continue` after `a != b`), which the ranges decide. Ahead of
        // egraph2 so the dead arms go with it. Wasm only, opt-in:
        // `PLIRON_VRP2=1`.
        step("vrp2", "vrp", Gate::OptIn("PLIRON_VRP2"), s_vrp2),
        // Again once the late steps made loop-carried shift amounts
        // (foldhash's `sponge_len`) constant.
        step("wide128b", "wide128", Gate::Env("PLIRON_WIDE128"), s_wide128).needs(shape::I128),
        // `PLIRON_MERGETHREAD2=1`: merges whose branch the edges'
        // constants decide through the body, once the late steps made those
        // constants (foldhash's `sponge_len` joins after `wide128b`).
        step("mergethread2", "", Gate::OptIn("PLIRON_MERGETHREAD2"), s_mergethread2).needs(shape::CONDBR),
        // Tight late pure-loop unroll for loops that became branchless in
        // `ifconv2`/`cmp3`/`mergechain` (e.g. static `binary_search` tables).
        step(
            "unroll3",
            "unroll",
            Gate::All(&[JT, Gate::Env("PLIRON_UNROLL"), Gate::OptIn("PLIRON_UNROLL2")]),
            s_unroll3,
        )
        .needs(shape::LOOPS)
        .creates_all(),
        step(
            "clif_constload2",
            "clif_constload",
            Gate::OptIn("PLIRON_CLIF_CONSTLOAD"),
            s_clif_constload,
        )
        .needs(shape::MEM),
        Step {
            name: "egraph2",
            bisect: Some("egraph2"),
            stat: "",
            verify: false,
            mutates: true,
            cached: true,
            shape: 0,
            any: 0,
            creates: u32::MAX & !shape::I128,
            gate: Gate::Env("PLIRON_EGRAPH2"),
            run: s_egraph,
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // `PLIRON_LOADFWD3`: post-`egraph2` load forwarding (default on via
        // `DEFAULT_ON`, `=0` off; `PLIRON_LOADFWD3_NOPRE=1` skips the 3rd
        // `LOADPRE` hoisting pass). `egraph2` GVN-merges address expressions
        // that were distinct before `slotprom`/`jumpthread` (e.g. `lol_html`
        // `tag_name_state` / `tag_open_state` `load.i8 v29` + `uload8.i64 v29`),
        // exposing duplicate byte reloads that earlier `loadfwd`/`loadfwd2`
        // could not match.
        step("loadfwd3", "loadfwd2", Gate::OptIn("PLIRON_LOADFWD3"), s_loadfwd3)
            .needs(shape::LOAD),
        // Dual of `unreach::phicmp`: reconstruct `icmp cc, lhs, p_m (+ off)`
        // directly before `brif` uses when an `i8` block param receives
        // `icmp cc, lhs, arg_m + off` on every incoming edge (opt-in:
        // `PLIRON_CMPPARAM_RECONST=1`).
        step(
            "cmpreconst",
            "edgeknown",
            Gate::OptIn("PLIRON_CMPPARAM_RECONST"),
            s_cmpreconst,
        )
        .needs(shape::BPARAM | shape::CONDBR),
        // Demanded bits: masks nobody reads go, and narrow i8/i16 chains
        // that are extended or stored narrow are rebuilt wide (the
        // `ireduce` `uxtb`s and the root extend on aarch64, the per-op
        // `& 255` on wasm). After egraph2, whose `ireduce` push-down
        // would undo the widening.
        // Default on (`DEFAULT_ON`); `PLIRON_DEMANDED=0` off. Needs
        // `PLIRON_LUCARRY` (also default on) or regex's varint loop
        // pays a back-edge copy.
        step("demanded", "demanded", Gate::OptIn("PLIRON_DEMANDED"), s_demanded),
        step("satclamp", "satclamp", Gate::OptIn("PLIRON_SATCLAMP"), s_satclamp),
        step("rangechk", "rangechk", Gate::OptIn("PLIRON_RANGECHK"), s_rangechk),
        // Clone a small merge block for the pred edge whose arm fact +
        // arg ranges decide insts the join cannot (UTF-8 decode `c <
        // 128` on the ASCII edge): `icmp`/`uextend`/`iadd` -> `+1`.
        // Runs after `egraph2`, which creates the shared merge tails
        // this specializes.
        step("esplit", "esplit", Gate::OptIn("PLIRON_ESPLIT"), s_esplit)
            .needs(shape::BPARAM | shape::CONDBR),
        // egraph2's GVN merges per-edge check tails into one shared
        // block, breaking hot-path fall-through with a merge hop (the
        // chars decode loop: 2.1x vs LLVM; `EGRAPH2=0` 1.08x). Re-dup
        // the small brif/return blocks into their jump preds.
        step("taildup4", "", Gate::OptIn("PLIRON_TAILDUP4"), s_taildup4)
            .needs(shape::BLOCKS2),
        // x64 scan-loop recurrence isolation; opt-in while collateral is
        // measured. See taildup::run_latch.
        step(
            "taildup_latch",
            "taildup_latch",
            Gate::OptIn("PLIRON_TAILDUP_LATCH"),
            s_taildup_latch,
        )
        .needs(shape::BLOCKS2),
        // Late `ivptr` + `ivdown` after `looprot2`/`egraph2` fold outer-loop
        // address chains (`insertion_sort_shift_left`'s descending `start - i`
        // inner shift loop). Replaces the back-edge address def in-place with
        // `p + s`, folds `s` into load/store offsets, and shifts latch-block
        // pre-increment `ne` compares onto the post-decrement counter.
        step("ivptr2", "ivptr", Gate::OptIn("PLIRON_IVPTR_DEF"), s_ivptr2).needs(shape::LOOPS),
        // Legality, not optimization: `iconst.i128` reaches isel with no
        // lowering rule and panics. Any pass can mint one, so sweep last.
        Step {
            name: "iconst128",
            bisect: None,
            stat: "",
            verify: false,
            mutates: true,
            cached: false,
            shape: 0,
            any: 0,
            creates: shape::CREATED,
            gate: Gate::Always,
            run: |p, _an| {
                // `post_sweep` is an optimization sweep; don't let giant-mode
                // `slotmerge`/`deadslot` setting `since_reap` trigger it on
                // 100k+ inst functions (only the `iconst128_sweep` lowering runs).
                let reap = p.since_reap && p.clctx.func.dfg.num_insts() <= giant_max();
                p.since_reap = false;
                // No i128-typed value means no `iconst.i128` (and
                // `post_sweep`'s widened folds can't mint one — their
                // `iconst(ty)` emissions take `ty` from an existing
                // value): a fresh type scan gates the legality sweep
                // exactly, without trusting `creates` bookkeeping.
                let i128 = has_i128(&p.clctx.func);
                clifpeep::iconst128(&mut p.clctx.func, reap, p.target.is_x64(), i128)
            },
            site: std::sync::OnceLock::new(),
            alloc_site: std::sync::OnceLock::new(),
            effects: effect::ALL,
        },
        // Cancel offsetting constant displacements in indexed memory addresses:
        // `load ((base - K) + idx) + K` -> `load (base + idx) + 0` on targets
        // with `[base, idx]` but no `[base, idx, #disp]` (AArch64).
        step("offcancel", "offcancel", Gate::OptIn("PLIRON_LOAD_OFFCANCEL"), s_offcancel)
            .needs(shape::MEM),
        // `h + (a+b <u a ? 1 : 0)` carry chains -> one i128 pair add, so
        // isel emits `adds;adc` (aarch64) / `add;adc` (x64) riding the
        // sum's own flags. aarch64's CARRYCINC+flag_twin already reach
        // `adds;csinc` from the i64 spelling (a wash there); x64 has no
        // `select`-form fold — this is its route to `adc`. montgomery's
        // per-limb `c = c_ + z1`. Native only: i128 on wasm legalizes
        // to more i64 ops than the select it replaces.
        step("carrychain", "", Gate::OptIn("PLIRON_CARRYCHAIN"), s_carrychain),
        // After everything: the `end + -1` bound and the stepped pointer
        // only settle into one block at the end (parse_only).
        step("stepcmp", "", Gate::OptIn("PLIRON_STEPCMP"), s_stepcmp).needs(shape::LOOPS),
        // Rebase `iadd p, K` uses through a dominating `w = iadd p, J`
        // so a load's base dies at the fused inst and aarch64
        // post-index fires (`p + 2` in the UTF-8 decode arm → `p' + 1`).
        // Must be the last inst-mutating step — `iconst128`'s
        // `post_sweep` re-folds `(x+k1)+k2` back to `x+(k1+k2)`.
        step("rebase", "rebase", Gate::OptIn("PLIRON_REBASE"), s_rebase),
        // Rebase `iadd X, b` through proven param-difference invariants
        // onto a canonical `iadd root, b` so slot addresses fold into
        // `[p, #K]` (UTF-8 scan's index-param pairs). After iconst128:
        // `post_sweep` would re-funnel `iadd (iadd root, b), K`.
        step("lsr", "lsr", Gate::OptIn("PLIRON_LSR"), s_lsr).needs(shape::LOOPS),
        // `base + i * S` (S not a power of two) carried as a pointer IV:
        // brotli's 20-byte `nodes[i + 1]` per position. Opt-in.
        step("ivsr", "", Gate::OptIn("PLIRON_IVSR"), s_ivsr).needs(shape::LOOPS),
        // Distribute `ishl(iadd(x, C), K)` out of load/store addresses so
        // accesses sharing `(base, x, K)` share one `base + (x << K)` pointer
        // and fold `C << K` into the memory displacement. Default-on on x86-64;
        // `PLIRON_ADDRDIST=1` forces other targets, `=0` disables everywhere.
        step("addrdist", "addrdist", Gate::Env("PLIRON_ADDRDIST"), s_addrdist),
        // Late trees: egraph2/rebase/lsr re-associate bor chains and
        // normalize loads after the first ldmerge (Min4's stack-copy
        // compare loop is built there).
        step("ldmerge2", "ldmerge", Gate::OptIn("PLIRON_LDMERGE"), s_ldmerge),
        // Fold contiguous `insertlane` chains fed by adjacent `notrap` scalar
        // `load`s into one wide vector `load` (CubeCL `matmul_entry_lhs_f32`
        // epilogue). Opt-in: `PLIRON_INSLOAD=1`.
        step("insload", "insload", Gate::OptIn("PLIRON_INSLOAD"), s_insload),
        // Fold full-width `insertlane` chains updating every lane of a float
        // vector with `fma(shared_a, w_k, extractlane(prev, k))` into one
        // `fma(splat(shared_a), wvec, acc)` (CubeCL `direct_conv2d`
        // `nin_1_nout_16`: `81 -> ~30` insns/iter, `0 -> 4 fmla.4s`).
        // Opt-in: `PLIRON_INSFMA=1`.
        step("insfma", "insfma", Gate::OptIn("PLIRON_INSFMA"), s_insfma),
        // Adjacent `store.i8` pairs fed by adjacent `load.i8`s (scalarized
        // 2-byte aggregate copies in sort swaps) widen to `i16`. After
        // ldmerge2: its rewrites create new byte-pair sources.
        step("stmerge", "stmerge", Gate::OptIn("PLIRON_STMERGE"), s_stmerge),
        // Same-block redundant-store cleanup (Rule A: overwritten stores with
        // commutative `iadd` address canonicalization; Rule B: redundant byte
        // re-stores matching a live little-endian wide store). Opt-in:
        // `PLIRON_LOCAL_STORE_DSE=1`.
        step("localdse", "dse", Gate::OptIn("PLIRON_LOCAL_STORE_DSE"), s_localdse)
            .needs(shape::STORE),
        // Cross-block redundant-store elimination along single-pred chains
        // (`StackItem::into_owned`). Opt-in: `PLIRON_DOM_STORE_DSE=1`.
        step("domstore", "domstore", Gate::OptIn("PLIRON_DOM_STORE_DSE"), s_domstore)
            .needs(shape::STORE),
        // Widen `load.i32`/`uload32` followed by `load.i64` at the same address
        // (same block, or sole-pred `brif` target on an in-bounds stack slot)
        // into one `load.i64` + `ireduce.i32`. Opt-in: `PLIRON_WIDEN_LOAD_PAIR=1`.
        step("widenpair", "loadfwd", Gate::OptIn("PLIRON_WIDEN_LOAD_PAIR"), s_widenpair)
            .needs(shape::LOAD),
        // Guarded byte-compare cascades (unrolled slice equality):
        // a wide-compare fast path on the edge into the first compare
        // block. After ldmerge2 — the same late trees are done.
        step("cmpmerge", "cmpmerge", Gate::OptIn("PLIRON_CMPMERGE"), s_cmpmerge),
        // Short-circuit compare chains (`brif icmp, T(args), next` xN
        // with identical exit edges) merge into one block computing
        // the bor/band of the compares, so aarch64 emits
        // `cmp; ccmp; …; b.cc` — compression's scan loops. After
        // cmpmerge: both consume late compare chains, and cmpmerge's
        // wide-compare fast paths are the better rewrite where they
        // apply. Opt-in: `PLIRON_ORCMP=1`.
        step("orcmp", "orcmp", Gate::OptIn("PLIRON_ORCMP"), s_orcmp)
            .needs(shape::CONDBR),
        // Cold tails identical modulo iconst immediates (error
        // constructions after unrolls) share one param'd copy; each
        // member keeps its block and shrinks to `iconsts; jump M(args)`.
        // Before brhint: stubs replace members' terminators.
        step("tailmergep", "tailmergep", Gate::OptIn("PLIRON_TMPARAM"), s_tailmergep)
            .needs(shape::BLOCKS2),
        step("tailmerge_late", "", Gate::OptIn("PLIRON_TAILMERGE_STORE"), s_tailmerge)
            .needs(shape::BLOCKS2),
        // `select c`/`brif c` inside a block whose every incoming edge
        // pins `c` (chars' `next().unwrap_or(0)` address/cursor clamps
        // -> dup `cmp` + `cmov` per tokenize char). Late: the clamps
        // ride along unchanged through every earlier transform.
        step("edgesel", "edgesel", Gate::Env("PLIRON_EDGESEL"), s_edgesel)
            .needs(shape::CONDBR),
        // Single-pred stubs whose jump args are computed in the stub
        // fold into the pred edge (`uext n; jump ret` -> the fib leaf
        // arm points at the shared return, no out-of-line hop). Late:
        // the stubs only exist once edgesink/egraph2 finish merging.
        step("stubhoist", "stubhoist", Gate::Env("PLIRON_STUBHOIST"), s_stubhoist)
            .needs(shape::BLOCKS2),
        // `brif c, A, B` where A/B are the same `return` (the emulated-EH
        // `brif flag, return, return` on void-forwarder and drop-free
        // exits) collapses to `jump`, freeing the whole flag chain. Own
        // step: mergechain's `brif_fold` never sees single-brif fns.
        step("commonret", "commonret", Gate::Env("PLIRON_COMMONRET"), s_commonret)
            .needs(shape::CONDBR),
        // Shared panic tails: every cold `call f; trap` of one callee
        // jumps to one copy. After tailmergep/stubhoist — it folds
        // tailmergep's per-shape shared blocks, and stubhoist would
        // hoist arg-only stubs back into hot preds.
        // The last sinks and hoists re-create values a dominating block
        // already holds (`idx + 1` on a loop's exit edge next to the
        // counter's own step): one more dominator GVN.
        // MEASUREMENT-ONLY late probe (PLIRON_MUTX_FOLD_LD): the field
        // loads only settle into direct v0+K form late — hoist them to
        // loop preheaders here so the last GVN can clean up. Never ship.
        cstep("mutxfoldld", "mutxfold", Gate::Env("PLIRON_MUTXFOLDLD_STEP"), s_mutxfoldld).needs(shape::LOOPS),
        step("dgvn3", "dgvn", Gate::Env("PLIRON_LATEGVN"), s_dgvn),
        // That GVN is also what shows a rotated loop's guard to be the
        // test the block's only predecessor just made.
        step("retest", "edgeknown", Gate::Env("PLIRON_RETEST"), s_retest).needs(shape::CONDBR),
        // Sink stores to local `explicit_slot`s whose reads/escapes are all
        // dominated by a single-pred cold block (`PLIRON_COLDSTORE_SINK=1`, opt-in).
        step("coldstore", "coldstore", Gate::OptIn("PLIRON_COLDSTORE_SINK"), s_coldstore)
            .needs(shape::SLOT | shape::STORE | shape::CONDBR),
        // Rotate `(h << k) ^ byte` hash recurrences so the shift input is
        // truncated instead of every loop iteration masking the xor
        // (`((h << 5) ^ b) & 0x7fff` in miniz). This must run late: the
        // egraph/CSE rounds first coalesce the recurrence's several
        // mask users into the single direct shape the proof expects.
        // Opt-in: `PLIRON_DEMSHIFT=1`.
        step("demshift", "demshift", Gate::OptIn("PLIRON_DEMSHIFT"), s_demshift)
            .needs(shape::BPARAM | shape::LOOPS),
        // Loop params in lockstep (`q = p + D`, D invariant: two pointers
        // of one zip, a duplicate the late GVN made) share one register;
        // `q`'s end test becomes `p`'s and folds. After the last GVN and
        // retest, which leave the shape. Opt-in: `PLIRON_IVMERGE=1`.
        step("ivmerge", "ivmerge", Gate::OptIn("PLIRON_IVMERGE"), s_ivmerge).needs(shape::LOOPS),
        // `x >=u 32` on a multiple of 32 is `x != 0` (png's `chunks_exact`
        // lengths, also the `p + D` ivmerge just made). Opt-in:
        // `PLIRON_TZCMP=1`.
        step("tzcmp", "tzcmp", Gate::Env("PLIRON_TZCMP"), s_tzcmp).needs(shape::CONDBR),
        // `p + 32 == 0` after an access through `p` (png's
        // `chunks_exact_mut` cursor at a rotated latch; see
        // `fold_top_page_tests`). Opt-in: `PLIRON_TOPPAGE_LATE=1`.
        step("toppage2", "toppage", Gate::Env("PLIRON_TOPPAGE_LATE"), s_toppage2).needs(shape::CONDBR),
        step("ivscale", "ivscale", Gate::OptIn("PLIRON_IVSCALE"), s_ivscale).needs(shape::LOOPS),
        step("ivstep_derived", "ivscale", Gate::OptIn("PLIRON_IVSTEP_DERIVED"), s_ivstep_derived)
            .needs(shape::LOOPS),
        // Late constant-stride counted pre-loop for multi-slice `chunks_exact`
        // loops whose vector bodies exist only after `slp`/`loopvec`
        // (`png::filter_internal` Avg/Sub/Up/Paeth). Opt-in: `PLIRON_MINTRIP_STEP=1`.
        step("mintrip_step", "mintrip", Gate::OptIn("PLIRON_MINTRIP_STEP"), s_mintrip_step)
            .needs(shape::LOOPS),
        // `ivmerge` can collapse a two-param Range loop (`for i in 0..4`)
        // into a single-param latch-bounded counter after the earlier `vrp`
        // steps have already run. Fold checks unlocked by the latch bound.
        step("vrp_post_iv", "vrp", Gate::OptIn("PLIRON_VRP_LATCH_RANGE"), s_vrp_post_iv)
            .needs(shape::CONDBR),
        // A cursor that a rotated loop's top block only steps is stepped
        // on the edges instead, next to the load of the same pointer
        // (post-index), so the block carries one cursor. After every
        // sink: `edgesink` would push the edge's add onto a split edge.
        step("bumpedge", "", Gate::Env("PLIRON_BUMPEDGE"), s_bumpedge).needs(shape::BPARAM),
        // Vector constants parked in an explicit slot (the NEON memchr
        // fast paths) become forwardable only after the late threading
        // simplifies the scan arms. Reuse loadfwd under a narrow
        // vector-roundtrip admission gate, then let deadslot drop the
        // frame bytes. Opt-in: `PLIRON_VECSLOTFWD=1`.
        step("vecslotfwd", "loadfwd2", Gate::OptIn("PLIRON_VECSLOTFWD"), s_vecslotfwd)
            .needs(shape::LOAD | shape::STORE),
        // A slot whose last store `dse3` deleted (after `slotmerge`)
        // still has its size, and the function a frame for it.
        step("deadslot", "deadslot", Gate::Env("PLIRON_DEADSLOT"), s_deadslot).needs(shape::SLOT),
        // After the last step that reads a call's results or a slot's
        // users: `call; return` becomes `return_call` when nothing in
        // this frame is visible to the callee. Default on: `PLIRON_SIBCALL=0` off.
        step("sibcall", "", Gate::OptIn("PLIRON_SIBCALL"), s_sibcall).needs(shape::CALL),
        // Ahead of `panicstub` (which turns a cold site's operands into a
        // shared tail's parameters): cheap hot values a cold block reads
        // are rebuilt there. Default on for aarch64 (`PLIRON_COLDREMAT_A64`); `=1` any target, `=0` off.
        step("coldremat", "coldremat", Gate::Env("PLIRON_COLDREMAT"), s_coldremat)
            .needs(shape::CALL),
        step("panicstub", "panicstub", Gate::OptIn("PLIRON_PANICSTUB"), s_panicstub)
            .needs(shape::CALL),
        // A zero counter stepped in lockstep with an index, whose only
        // use is `counter < bound`, is `index < start + bound` once
        // every entry proved `start + (bound - 1)` does not wrap. The
        // chars_mixed byte scan still has that counter after the last
        // GVN (the proof is `i0 + (length - 2)` against a bound of
        // `length - 1`). After the sinks, so nothing puts the
        // increment back. Opt-in: native was not timed.
        step("tripfold", "tripfold", Gate::OptIn("PLIRON_TRIPFOLD"), s_tripfold).needs(shape::LOOPS),
        // After every placement pass (the egraph elaborates a pure value
        // into the only arm that uses it): an arm holding one cheap
        // instruction gives it to the branch block and is move-only
        // again. Wasm only, opt-in: `PLIRON_ARMHOIST=1`.
        step("armhoist", "armhoist", Gate::OptIn("PLIRON_ARMHOIST"), s_armhoist).needs(shape::CONDBR),
        // Wasm: a value used twice moves next to its first use, and a
        // commutative first use takes it as its first operand, so the
        // emitter can `local.tee` it (`stkorder.rs`). After every
        // placement pass. Opt-in: `PLIRON_WASM_STKORDER=1`.
        step("stkorder", "stkorder", Gate::OptIn("PLIRON_WASM_STKORDER"), s_stkorder),
        // Constants an exception edge passes (drop flags, after edgefwd
        // dropped their forwarder pads) are defined in a cold landing
        // block of their own instead of being live across the call.
        // After every pass that reshapes edges. Opt-in: `PLIRON_EXNCONST=1`.
        step("exnconst", "exnconst", Gate::OptIn("PLIRON_EXNCONST"), s_exnconst).needs(shape::CALL),
        step("padslot", "padslot", Gate::OptIn("PLIRON_PADSLOT"), s_padslot).needs(shape::CALL),
        // Late: edge-arg substitution needs the final branch shapes
        // (unrolled exit arms compare a counter and pass its constant).
        step("eqedge", "eqedge", Gate::OptIn("PLIRON_EQEDGE"), s_eqedge).needs(shape::CONDBR),
        // A back-edge arg computed inside its loop overlaps the header
        // parameter's live range; evaluating it at the edge tail makes
        // the ranges abut so the blockparam merge goes through — LLVM's
        // `add x0, x0, #1; b` back edge instead of `add; mov; b`. Last
        // mutating step: a later GVN would fold the per-edge copies back
        // into the shared def they came from.
        step("argtail", "argtail", Gate::OptIn("PLIRON_ARGTAIL"), s_argtail).needs(shape::LOOPS),
        // Memory accesses a rotated loop still reads through the
        // pre-update cursor re-base onto the recurrence step they are
        // dominated by (`uload8 p+1` -> `uload8 w+0`), so the pre-update
        // param dies at the step and the back-edge copy coalesces
        // (compress_inner's 59.5k-exec `mov x5, x8`). Opt-in:
        // `PLIRON_MEMREBASE=1`. After argtail: both reshape back-edge
        // live ranges, and argtail's per-edge copies should settle first.
        step("memrebase", "memrebase", Gate::OptIn("PLIRON_MEMREBASE"), s_memrebase)
            .needs(shape::LOOPS | shape::MEM),
        // Same-block reorder of post-step pre-update uses above the
        // recurrence step (`store p, …` reading the pre-update count
        // hoisted over the writeback store), so the pre-update param
        // dies at the step and the back-edge copy coalesces in place —
        // follow_epsilons' ~439k `mov lr, x21`s. After memrebase: both
        // attack the same copies, memrebase's rewrite is the strictly
        // better one when it fires. Opt-in: `PLIRON_STEPSINK=1`.
        step("stepsink", "stepsink", Gate::OptIn("PLIRON_STEPSINK"), s_stepsink)
            .needs(shape::LOOPS | shape::MEM),
        // Second copypair run, after egraph2: constant-size memcpy
        // expansions enter the pipeline already grouped (loads first,
        // stores second) but carry no `can_move` protection, so the
        // egraph2 elaborator re-places every load next to its single
        // use and the run reaches the emitter interleaved — unpairable.
        // The first copypair (before ldmerge) predates that damage and
        // cannot recognize the still-grouped shape; this run sees the
        // interleaved shape it is built for. Opt-in: `PLIRON_COPYPAIR2=1`.
        step("copypair2", "copypair", Gate::OptIn("PLIRON_COPYPAIR2"), s_copypair)
            .needs(shape::STORE),
        // Adjacent scalar qword copies/swaps -> one unaligned 16-byte
        // vector access per side. This is the x64 form of the copypair
        // size win plus PikeVM's `mem::swap` shape; it runs after the
        // egraph elaborator's final load/store placement. Opt-in:
        // `PLIRON_MEMWIDE=1`.
        step("memwide", "memwide", Gate::OptIn("PLIRON_MEMWIDE"), s_memwide)
            .needs(shape::LOAD | shape::STORE),
        // Coalesce adjacent constant narrow integer stores into wider
        // little-endian stores (`2x i8 -> i16`, `4x i8 -> i32`, `8x i8 ->
        // i64`) on x86-64. Default on (`PLIRON_STOREMERGE=0` off).
        step("storemerge", "storemerge", Gate::Env("PLIRON_STOREMERGE"), s_storemerge)
            .needs(shape::STORE),
        // Repeated invariant adjacent i64 store pairs (the unrolled
        // 20-byte ZopfliNode fill) -> one vector load feeding `store.i64x2`s.
        // Runs after memrebase so the final loop addressing has settled;
        // nothing later rewrites memory shapes. Opt-in: `PLIRON_VSTPAIR=1`.
        step("vstpair", "vstpair", Gate::OptIn("PLIRON_VSTPAIR"), s_vstpair)
            .needs(shape::LOAD | shape::STORE),
        // Interleaved vector accesses (loopvec's interleave groups, SLP)
        // as aarch64 structure loads/stores: `S` contiguous vectors pulled
        // apart or put together by byte shuffles become one `ld3`/`ld4`/
        // `st3`/`st4`. Last of the memory steps: nothing after reasons
        // about these ops. Opt-in: `PLIRON_A64_LDN=1`.
        step("ldn", "ldn", Gate::OptIn("PLIRON_A64_LDN"), s_ldn).needs_any(shape::LOAD | shape::STORE),
        // Lane-narrowing stores of each unrolled group (`u32 -> u8`) as one
        // 16-byte store of a `uzp1` tree. Opt-in: `PLIRON_A64_NSTMERGE=1`.
        step("nstmerge", "ldn", Gate::OptIn("PLIRON_A64_NSTMERGE"), s_nstmerge).needs(shape::STORE),

        // armmerge's `change_to_alias` and the late edge/thread steps
        // leave uniform-input params (every in-edge arg resolving to one
        // root — StdoutLock's write dispatch feeding v750/v778/v142/v143
        // on all ~45 arms; demangle's joins each fed distinct
        // `iconst 1`s). No merge pass runs after them: regalloc merges a
        // uniform arg for free, but a refused merge (bundle overlap)
        // pays an edge move per arm. One last sameargs round collapses
        // them (StdoutLock block95: 5 params -> 1; demangle block137:
        // 3 -> 1). Opt-in under `PLIRON_SAMEARG4=1`.
        step(
            "sameargs4",
            "sameargs",
            Gate::All(&[Gate::Env("PLIRON_SAMEARG"), Gate::OptIn("PLIRON_SAMEARG4")]),
            s_sameargs,
        )
        .needs_any(shape::BPARAM | shape::ICONST),
        // Rematerializable constants parked at a high dominator
        // (`constdedup` merges; cloning passes stamp them at entry)
        // pin a register across everything between — utf8_valid_up_to
        // banked 0..=8 in x2-x11 and paid five callee-saved pairs for
        // the ASCII loop's working set. Sink each def to the deepest
        // block still dominating its uses (never a deeper loop nest):
        // no new instructions, only shorter live ranges. Opt-in:
        // `PLIRON_CONSTSINK=1`.
        // Share one `uextend.i32` across multiple unsigned compares / wide
        // `uextend`s of a dirty narrow integer on aarch64. Placed after
        // `egraph2` so the egraph does not fold `icmp (uextend v), k` back
        // to narrow `icmp v, k` (which re-materializes a `uxtb` per site).
        step("shareuext", "shareuext", Gate::Env("PLIRON_SHARE_UEXT"), s_shareuext),
        // Rewrite `x & ((1 << n) - 1)` -> `x & ~(-1 << n)` on aarch64 so
        // `band_not` lowers to `lsl; bic` (dropping `sub #1`). Runs after
        // `egraph2` and before `constsink` so one `iconst -1` is shared per
        // block and sunk cleanly. Opt-in: `PLIRON_A64_MASKBIC=1`.
        step("maskbic", "maskbic", Gate::OptIn("PLIRON_A64_MASKBIC"), s_maskbic),
        // Sink single-use scalar `notrap` loads right before their sole same-block
        // consumer on x86-64 after `egraph2` hoisted them to block top, restoring
        // `sinkable_load` memory-operand folding and cutting spills. Opt-in: `PLIRON_X64_LOADSINK_USE=1`.
        step(
            "x64_loadsink",
            "clifpeep",
            Gate::OptIn("PLIRON_X64_LOADSINK_USE"),
            s_x64_loadsink,
        )
        .needs(shape::LOAD),
        step(
            "a64_loadsink",
            "clifpeep",
            Gate::OptIn("PLIRON_A64_LOADSINK_USE"),
            s_a64_loadsink,
        )
        .needs(shape::LOAD),
        step("constsink", "constsink", Gate::OptIn("PLIRON_CONSTSINK"), s_constsink)
            .needs(shape::ICONST),
        // Last: static branch hints for emission-time placement
        // (`PLIRON_PLACE=1`); nothing after this may replace a terminator.
        step("brhint", "", Gate::OptIn("PLIRON_BRHINT"), s_brhint).needs(shape::MULTI),
        // Repair static data guesses that are unreliable inside loops;
        // layout metadata only, so it is safe after brhint (`PLIRON_LOOPPLACE=1`).
        step("loopplace", "", Gate::OptIn("PLIRON_LOOPPLACE"), s_loopplace).needs(shape::LOOPS),
    ]
});

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::isa::TargetIsa;
    use cranelift_codegen::settings;
    use rustc_hash::{FxHashMap, FxHashSet};

    fn host_isa() -> std::sync::Arc<dyn TargetIsa> {
        let flags = settings::Flags::new(settings::builder());
        cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
            .expect("host ISA")
            .finish(flags)
            .expect("ISA flags")
    }

    /// `v1 = call f(v0)`; `block1` takes `v1` as its param — the shape a
    /// promoted load leaves behind when only one guarded path reaches
    /// it. `v2` is a second result for the dedup-carry case.
    const OPT_PTR: &str = "function %f(i64) -> i64 {
        sig0 = (i64) -> i64
        fn0 = %g sig0
    block0(v0: i64):
        v1 = call fn0(v0)
        v2 = iconst.i64 7
        v5 = iconst.i64 0
        v3 = icmp eq v0, v5
        brif v3, block0(v1), block1(v1)
    block1(v4: i64):
        return v4
    }";

    /// A `Pipe` over `func` with no facts but `nonnull`, for unit tests.
    fn with_test_pipe<R>(name: &str, func: Function, nonnull: FxHashSet<Value>, f: impl FnOnce(&mut Pipe) -> R) -> R {
    let isa = host_isa();
    let mut clctx = Context::for_function(func);
    let nowrite: FxHashMap<FuncRef, bool> = Default::default();
    let call_frozen: FxHashMap<FuncRef, u64> = Default::default();
    let nounwind: FxHashSet<FuncRef> = Default::default();
    let scoped: FxHashMap<Inst, Ptr<BasicBlock>> = Default::default();
    let invariant: FxHashSet<Inst> = Default::default();
    let block_region: FxHashMap<Block, Ptr<BasicBlock>> = Default::default();
    let prof: FxHashMap<Block, u64> = Default::default();
    let region_parent: pliron::cols::ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>> =
        Default::default();
    let nocap: FxHashMap<(Inst, u32), u64> = Default::default();
    let wclean: FxHashSet<(Inst, u32)> = Default::default();
    let mut nonnull = nonnull;
    let mut vfacts = crate::vfacts::VFacts::default();
    let mut derived = VMap::default();
    let mut frozen = FxHashMap::default();
    let mut noalias = FxHashSet::default();
    let mut scoped_na = FxHashSet::default();
    let mut deref = FxHashMap::default();
    let mut operand_frozen = FxHashMap::default();
    let mut lifetimes = Vec::new();
    let mut stats = Stats::default();
    let mut fact_bits = SecondaryMap::new();
    let flags = FnFlags::default();
    let uen_syms = FxHashMap::default();
    let mut p = Pipe {
        const_tables: &EMPTY_TABLES,
        region_nn: &EMPTY_RNN,
        fact_bits: &mut fact_bits,
        clctx: &mut clctx,
        isa: &*isa,
        fname: name,
        func_id: FuncId::from_u32(0),
        uen_syms: &uen_syms,
        nonnull: &mut nonnull,
        vfacts: &mut vfacts,
        derived: &mut derived,
        frozen: &mut frozen,
        noalias: &mut noalias,
        scoped_na: &mut scoped_na,
        deref: &mut deref,
        nowrite: &nowrite,
        call_frozen: &call_frozen,
        nounwind: &nounwind,
        scoped: &scoped,
        invariant: &invariant,
        operand_frozen: &mut operand_frozen,
        block_region: &block_region,
        prof: &prof,
        region_parent: &region_parent,
        inst_region: Default::default(),
        lifetimes: &mut lifetimes,
        renames: Vec::new(),
        site_facts: Default::default(),
        nocap: &nocap,
        wclean: &wclean,
        edge_kills: Vec::new(),
        dbg_slots: &Default::default(),
        target: crate::target::of_isa(&*isa),
        tcfg: isa.frontend_config(),
        simd: true,
        cmp64: true,
        has_eh: false,
        flags: &flags,
        prof_hook: None,
        dump: false,
        verify_full: false,
        unopt: false,
        since_reap: false,
        slots_merged: false,
        stats: &mut stats,
        carry_log: Vec::new(),
        fn_names: &[],
        corpus_syms: None,
        cur_step: "",
    };
        p.seed_fact_bits();
        f(&mut p)
    }

    /// A region-scoped `noalias` (an inlined callee's param) carried onto
    /// another value must stay scoped there: `noalias` without `scoped_na`
    /// is the function-wide fact, which makes the value an isolated root
    /// no foreign store can clobber. The carry inserted `noalias` first
    /// and then took the value for one that had been function-wide all
    /// along. A value that really was function-wide before keeps that.
    #[test]
    fn carry_keeps_noalias_scope() {
        let func = cranelift_reader::parse_functions(OPT_PTR)
            .unwrap()
            .remove(0);
        let v = |n: u32| Value::from_u32(n);
        let (v0, v1, v2) = (v(0), v(1), v(2));
        with_test_pipe("carry_keeps_noalias_scope", func, FxHashSet::default(), |p| {
            // `v1`: scoped. `v0`: function-wide (the caller's own param).
            p.noalias.insert(v1);
            p.scoped_na.insert(v1);
            p.noalias.insert(v0);
            p.seed_fact_bits();
            carry_one(p, v1, v2);
            assert!(p.noalias.contains(&v2));
            assert!(
                p.scoped_na.contains(&v2),
                "a scoped noalias fact became function-wide when carried"
            );
            carry_one(p, v1, v0);
            assert!(
                p.noalias.contains(&v0) && !p.scoped_na.contains(&v0),
                "a function-wide noalias value was scoped down"
            );
        });
    }

    /// The scoped value's read-only `deref` (an inlined `&self` callee's
    /// param) must not land on the function-wide value it is folded into
    /// (the caller's `&mut self`), with or without a `deref` of its own.
    #[test]
    fn carry_keeps_scoped_deref_off_wide_values() {
        let func = cranelift_reader::parse_functions(OPT_PTR)
            .unwrap()
            .remove(0);
        let v = |n: u32| Value::from_u32(n);
        let (v0, v1, v2, v4) = (v(0), v(1), v(2), v(4));
        with_test_pipe("carry_keeps_scoped_deref_off_wide_values", func, FxHashSet::default(), |p| {
            p.noalias.insert(v1);
            p.scoped_na.insert(v1);
            p.deref.insert(v1, (48, false));
            // Function-wide, writable.
            p.noalias.insert(v0);
            p.deref.insert(v0, (64, true));
            // Function-wide, no `deref` of its own.
            p.noalias.insert(v4);
            p.seed_fact_bits();
            carry_one(p, v1, v0);
            assert_eq!(p.deref.get(&v0), Some(&(64, true)), "a writable pointee became read-only");
            carry_one(p, v1, v4);
            assert_eq!(p.deref.get(&v4), None, "a region's read-only claim became function-wide");
            // A value with no facts takes the scope and the claim together.
            carry_one(p, v1, v2);
            assert!(p.scoped_na.contains(&v2));
            assert_eq!(p.deref.get(&v2), Some(&(48, false)));
        });
    }

    /// A block param's `nonnull` is true only on paths into its block;
    /// a uniform-feed merge (`pmap[param] = carrier`) makes the carrier
    /// the param's value *at those merge points*, not on paths that
    /// skip the block — so the fact must not spread to the carrier
    /// (`serde_derive`'s `Attr::get`: jtround folded the call result's
    /// null check and threaded `None` into `Some` code). Result→result
    /// dedups are universal equalities and still carry.
    #[test]
    fn carry_keeps_param_facts_scoped() {
        let func = cranelift_reader::parse_functions(OPT_PTR)
            .unwrap()
            .remove(0);
        let v = |n: u32| Value::from_u32(n);
        let (v1, v2, v4) = (v(1), v(2), v(4));
        assert!(matches!(func.dfg.value_def(v1), ValueDef::Result(..)));
        assert!(matches!(func.dfg.value_def(v2), ValueDef::Result(..)));
        assert!(matches!(func.dfg.value_def(v4), ValueDef::Param(..)));

        let mut nonnull = FxHashSet::default();
        nonnull.insert(v4);
        with_test_pipe("carry_keeps_param_facts_scoped", func, nonnull, |p| {
            // The buggy pair: a param's guarded nonnull onto the wider-scope
            // call result — must not transfer (different blocks: v4's site
            // doesn't cover v1's def).
            carry_one(p, v4, v1);
            assert!(
                !p.nonnull.contains(&v1),
                "param-scoped nonnull poisoned the merge carrier"
            );
            // Dedup carries still work: a result's mark reaches its
            // later-defined twin in the same block.
            p.nonnull.insert(v1);
            p.fact_bits[v1] |= fact_bits::NONNULL;
            carry_one(p, v1, v2);
            assert!(
                p.nonnull.contains(&v2),
                "same-block result->result carry dropped a covered fact"
            );
        });
    }

    /// Speculatively hoisting a `!nonnull` load (or a `vfacts`-ranged load)
    /// out of a guarded variant arm into a loop preheader must drop it from
    /// `p.nonnull` / `p.vfacts` and demote `nonnull` to `p.site_facts` at its
    /// original arm. Otherwise a later `loadfwd2` CSEs the loop's raw niche
    /// discriminant load with the hoisted load, and `fold_nulls_late` deletes
    /// the null-niche variant arm (`rapier3d::dynamics::ccd::sweeps::sweep_fast_body`).
    #[test]
    fn licm_speculative_hoist_demotes_nonnull_and_vfacts() {
        let src = r#"
function u0:0(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v2, v2)

block1(v3: i64, v4: i64):
    v5 = icmp ult v3, v1
    brif v5, block2, block6

block2:
    v6 = load.i64 notrap v0
    brif v6, block3, block4

block3:
    v7 = load.i64 notrap v0
    v8 = load.i8 notrap v0+8
    v9 = uextend.i64 v8
    v10 = iadd v7, v9
    v11 = iadd v4, v10
    jump block5(v11)

block4:
    v12 = iconst.i64 99
    v13 = iadd v4, v12
    jump block5(v13)

block5(v14: i64):
    v15 = iconst.i64 1
    v16 = iadd v3, v15
    jump block1(v16, v14)

block6:
    return v4
}
"#;
        let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let v = |n: u32| Value::from_u32(n);
        let (v0, v6, v7, v8) = (v(0), v(6), v(7), v(8));
        let mut nonnull = FxHashSet::default();
        nonnull.insert(v7);
        with_test_pipe("licm_spec_demote", func, nonnull, |p| {
            p.deref.insert(v0, (16, false));
            p.vfacts.range.insert(v8, (8, 0, 1));
            let mut an = Analysis::default();
            let k = s_licm(p, &mut an);
            assert!(k > 0, "expected LICM to hoist invariant loads from deref pointer");
            assert!(
                !p.nonnull.contains(&v7),
                "speculatively hoisted !nonnull load stayed in global p.nonnull"
            );
            assert!(
                p.site_facts.nonnull.contains_key(&v7),
                "expected hoisted !nonnull load to be demoted to site_facts at its original arm"
            );
            assert!(
                !p.vfacts.range.contains_key(&v8),
                "speculatively hoisted ranged load kept its global vfacts.range"
            );
            // Even if loadfwd2 aliases the raw discriminant load `v6` to `v7`,
            // `fold_nulls_late` must NOT fold `brif v6, block3, block4`!
            let _ = s_loadfwd2(p, &mut an);
            carry_aliases(p, &mut an);
            let folds = jumpthread::fold_nulls_late(
                &mut p.clctx.func,
                p.nonnull,
                p.derived,
                &p.site_facts,
            );
            assert_eq!(folds, 0, "discriminant branch must not fold via speculated !nonnull load");
            let _ = v6;
        });
    }

    #[test]
    fn vecprep_skips_non_simd_targets() {
        let src = r#"
function u0:0(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = icmp ult v0, v1
    brif v2, block2, block1

block2:
    v3 = iconst.i32 7
    v4 = icmp eq v0, v3
    brif v4, block4, block1

block1:
    brif v2, block5, block6

block4:
    v5 = iconst.i32 1
    return v5

block5:
    v6 = iconst.i32 2
    return v6

block6:
    v7 = iconst.i32 3
    return v7
}
"#;
        let f_nosimd = cranelift_reader::parse_functions(src).unwrap().remove(0);
        with_test_pipe("vecprep_nosimd", f_nosimd, FxHashSet::default(), |p| {
            p.target = pliron_cfg::target::Target::wasm32();
            p.simd = false;
            let before = p.clctx.func.display().to_string();
            let mut an = Analysis::default();
            let k = s_vecprep(p, &mut an);
            assert_eq!(k, 0, "s_vecprep must not mutate non-SIMD targets");
            assert_eq!(p.clctx.func.display().to_string(), before);
        });

        let f_simd = cranelift_reader::parse_functions(src).unwrap().remove(0);
        with_test_pipe("vecprep_simd", f_simd, FxHashSet::default(), |p| {
            p.target = pliron_cfg::target::Target::wasm32();
            p.simd = true;
            let mut an = Analysis::default();
            let k = s_vecprep(p, &mut an);
            assert!(k > 0, "s_vecprep should still run when p.simd is true");
        });
    }

    /// Regression test: `s_ifconv2` must include `clifpeep::cparm`'s mutation
    /// count in its return value so exact fixed-point gates (`licm3`,
    /// `loadfwd3`, `PLIRON_REPEAT_GATE`) never treat a `cparm`-only mutation
    /// as idle (caught by `futures-util` `SharedPollState::stop_polling`).
    #[test]
    fn ifconv2_reports_cparm_mutations() {
        let src = r#"
function u0:0(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 1
    jump block1(v1)

block1(v2: i32):
    v3 = iconst.i32 0
    v4 = icmp ne v2, v3
    brif v4, block2, block3

block2:
    v5 = iadd v0, v2
    v6 = iconst.i32 1
    jump block1(v6)

block3:
    return v0
}
"#;
        let f = cranelift_reader::parse_functions(src).unwrap().remove(0);
        with_test_pipe("ifconv2_cparm_k", f, FxHashSet::default(), |p| {
            let mut an = Analysis::default();
            let k = s_ifconv2(p, &mut an);
            assert!(k > 0, "s_ifconv2 must report cparm mutations even when ifconv returns 0");
        });
    }
}

fn vec_nnthread() -> bool {
    static M: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_NNTHREAD", "1"));
    *M
}

fn unroll2_nullfold() -> bool {
    static M: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_NULLFOLD", "1"));
    *M
}
