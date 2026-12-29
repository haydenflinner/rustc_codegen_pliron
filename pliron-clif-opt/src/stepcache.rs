//! Per-step and whole-pipeline memoization (`PLIRON_STEPCACHE`, default on; `=0` off).
//!
//! A pipeline step is a pure function of `(step name, backend build id,
//! input function state, the FnJob input maps, the `PLIRON_*` vars it
//! reads)`, so each step's output is content-addressed on disk. Two
//! files per function input, under `$PLIRON_CACHE_DIR` (or
//! `~/.cache/pliron-steps`):
//!
//! - `pipe/<key>` — `Vec<PipeVariant>`: whole-pipeline results. A hit
//!   replays the output func + `derived` + stats + bisect draws in one
//!   read. Each variant carries the env reads its run made *and* the
//!   list of steps that ran — a gate flip that changes the step list
//!   misses even when every recorded read happens to match.
//! - `step/<key>` — `Vec<StepEntry>`: per-step results for the
//!   expensive (`Step.cached`) passes, loaded once per function and
//!   written once at pipeline end. This is the partial-invalidation
//!   fallback: a gate flip misses the pipe variants, runs the
//!   pipeline, and still hits every step whose input hash and read-set
//!   are unchanged.
//! - `cgu/<key>` — the CGU tier (`PLIRON_CGUCACHE`, default on, the
//!   backend's `src/cgucache.rs`): a whole codegen unit's published
//!   facts and object.
//! - `code/<key>` — the opt-in compile tier (`PLIRON_CODECACHE=1`,
//!   `codecache.rs`): one function's Cranelift compile, keyed on its
//!   final CLIF. Its hit rules are in that module.
//!
//! Function identity for keys is a hash of `(stencil, params-walk,
//! derived)` — `params` is walked (`PrimaryMap` order is stable), not
//! serialized, because its internal `HashMap` serializes in
//! per-process-random order. Steps chain: each stored `out_hash` is
//! the next step's input hash, so a hit never re-hashes the function.
//! The FnJob fact maps hash once per function (`fnh`). A step that
//! leaves the state byte-identical stores no `func` — hits then
//! replay as a tiny `derived`/stats update.
//!
//! Correctness contract: all IO/serde failure degrades to a miss —
//! the cache must never break a build. Concurrent writers can lose
//! variants (last-writer-wins per file); that costs hit rate, never
//! correctness, because every variant is a real output for its
//! recorded `(ran, reads)` pair.
//!
//! Size is bounded by `PLIRON_STEPCACHE_MB` (default 2048, `0` =
//! uncapped): LRU eviction by file mtime across every tree combined
//! (`pipe`, `step`, `code`, `cgu` and the `reads` sets the pipe variants
//! name), hits touching their file. Eviction is a scan-and-delete with no
//! coordination — a deleted file is just a future miss — rate-limited
//! across processes by the `.evictscan` marker and run at most once
//! per process on the first store, synchronously. The cap is
//! soft: a compile may overshoot it until the next scan.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::function::{FunctionParameters, FunctionStencil};
use cranelift_codegen::ir::entities::UserExternalNameRef;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Function, UserExternalName, Value};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::config::{config, reads_begin, reads_take};
use crate::pipeline::{Analysis, Pipe, Stats, Step, HK_HASHBYTES, HK_WRITES};

#[derive(Serialize, Deserialize)]
struct Variant {
    /// `(var, value)` env reads the producing run made. A hit requires
    /// every recorded read to equal the current config — vars not read
    /// cannot have affected the output, so their current value is
    /// irrelevant (that is what makes gate flips surgical).
    reads: Vec<(String, Option<String>)>,
    /// Hash of the post-step function state — the chain link.
    out_hash: [u8; 32],
    /// `None` when the step left the function byte-identical.
    func: Option<(FunctionStencil, FunctionParameters)>,
    /// Whole post-step `derived` map (only ifconv writes it today).
    derived: Vec<(Value, Value)>,
    /// `(d, w)` pairs `carry_one` applied during the step. Replayed on
    /// hit so carried facts land exactly as the real run left them.
    /// Never needed in `in_hash`: fact entries are claims about the
    /// identical func state the hash already covers — a variant made
    /// under a different fact set still produces a valid output (the
    /// run's facts stayed true, unused extra facts only cost opts).
    facts: Vec<(Value, Value)>,
    stats: StatDelta,
    /// Per-position symbol for each `user_named_funcs` entry —
    /// lets a consumer CGU remap `FuncId` indices (empty = verbatim,
    /// shared numbering only). See `uen_names`/`uen_remaps`.
    names: Vec<Option<String>>,
    k: usize,
}

/// All cached results for one `(step, input-state)` in a function's
/// step file — one entry per distinct input the step ever saw.
#[derive(Serialize, Deserialize)]
pub(crate) struct StepEntry {
    step: String,
    in_hash: [u8; 32],
    variants: Vec<Variant>,
}

#[derive(Serialize, Deserialize, Clone)]
struct PipeVariant {
    /// Digest of the `(var, value)` reads the producing run made
    /// (`read_set_digest`); the pairs are in the `reads` file of that
    /// digest, shared by every variant with the same reads (a crate's
    /// ten thousand functions make a few hundred distinct sets, and the
    /// list was most of each entry's bytes).
    rs: [u8; 32],
    /// Step names that ran, in order. Gate flips that only change
    /// *which* steps run (`Gate::Flag` reads `p.flags`, not the env,
    /// so it isn't in `reads`) are caught by comparing this against a
    /// fresh `selection()` at lookup time.
    ran: Vec<String>,
    func: (FunctionStencil, FunctionParameters),
    derived: Vec<(Value, Value)>,
    /// Carry pairs applied across the pipeline (see `Variant::facts`).
    facts: Vec<(Value, Value)>,
    stats: StatDelta,
    /// `bisect` units this function drew — replayed on hit so
    /// `PLIRON_OPT_BISECT` numbering matches an uncached run.
    draws: u64,
    /// Same contract as `Variant::names`.
    names: Vec<Option<String>>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Default)]
struct StatDelta {
    threaded: usize,
    dead_params: usize,
    dominated_folds: usize,
    unreached: usize,
    peeped: usize,
    merged: usize,
    dupd: usize,
    forwarded: usize,
    slot_dse: usize,
}

impl StatDelta {
    fn of(s: &Stats) -> Self {
        Self {
            threaded: s.threaded,
            dead_params: s.dead_params,
            dominated_folds: s.dominated_folds,
            unreached: s.unreached,
            peeped: s.peeped,
            merged: s.merged,
            dupd: s.dupd,
            forwarded: s.forwarded,
            slot_dse: s.slot_dse,
        }
    }
    fn delta(before: &Stats, after: &Stats) -> Self {
        let (b, a) = (Self::of(before), Self::of(after));
        Self {
            threaded: a.threaded.wrapping_sub(b.threaded),
            dead_params: a.dead_params.wrapping_sub(b.dead_params),
            dominated_folds: a.dominated_folds.wrapping_sub(b.dominated_folds),
            unreached: a.unreached.wrapping_sub(b.unreached),
            peeped: a.peeped.wrapping_sub(b.peeped),
            merged: a.merged.wrapping_sub(b.merged),
            dupd: a.dupd.wrapping_sub(b.dupd),
            forwarded: a.forwarded.wrapping_sub(b.forwarded),
            slot_dse: a.slot_dse.wrapping_sub(b.slot_dse),
        }
    }
    fn apply(&self, s: &mut Stats) {
        s.threaded += self.threaded;
        s.dead_params += self.dead_params;
        s.dominated_folds += self.dominated_folds;
        s.unreached += self.unreached;
        s.peeped += self.peeped;
        s.merged += self.merged;
        s.dupd += self.dupd;
        s.forwarded += self.forwarded;
        s.slot_dse += self.slot_dse;
    }
}

/// A bisect budget makes cache replay unsound: a hit replays the
/// producer's `ran` list, but the consumer's remaining budget may
/// require fewer transforms — `bisect_skip` only renumbers, it cannot
/// un-run a step. Bisection is a debugging tool; keep it exact by
/// turning both cache tiers off while `PLIRON_OPT_BISECT` is set.
// r[impl par.cache.bypass]
pub fn bisecting() -> bool {
    static B: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::config::bisect_limit().is_some());
    *B
}

static DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Disable the step cache in-process (e.g., for an in-memory runtime JIT
/// embedder that never wants on-disk step/pipe cache I/O or hashing).
/// Only affects caching, never which optimization steps run.
pub fn disable() {
    DISABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn enabled() -> bool {
    if DISABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    // `PLIRON_STEPCACHE` is process-fixed and excluded from read
    // recording (it configures the cache, not the computation), so a
    // one-time parse is safe — called per cached step per function.
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| config().is("PLIRON_STEPCACHE", "1") && !bisecting());
    *ON
}

/// `PLIRON_PIPECACHE`: whether a function's pipeline goes through the
/// pipeline tiers (disk `pipe/` and the in-process `PLIRON_MEMCACHE`). `1`
/// (default) every function, `0` none, `opt` only functions that get the
/// optimizing pipeline (`Pipe::unopt` false). At opt-level 0 the pipeline
/// is the `Gate::Always` steps and costs less than keying, storing and
/// replaying it: rg's dev build (cargo's defaults, cold step cache) 175.7G
/// instructions with no step cache, 248.7G with this tier, 205.7G with it
/// warm (`docs/history/2026-12-25-cgu-tier-g.md`). The CGU and compile
/// tiers do not depend on it. Cache configuration: not recorded, not keyed.
pub fn pipe_tier(unopt: bool) -> bool {
    static MODE: std::sync::LazyLock<u8> = std::sync::LazyLock::new(|| {
        match config().get("PLIRON_PIPECACHE") {
            Some("0") => 0,
            Some("opt") => 2,
            _ => 1,
        }
    });
    match *MODE {
        0 => false,
        2 => !unopt,
        _ => true,
    }
}

/// `PLIRON_PIPECACHE_SLRANK=1` (opt-in, 2026-12-25): the whole-pipeline
/// key reads a `-g` function's source locations by rank, not by id. A
/// function's CLIF srclocs are its CGU's location ids (lowering puts them
/// on base 0), which `dbg::compact` numbers in table order: an edit
/// anywhere earlier in the CGU shifts every later function's ids, and its
/// key missed though nothing in it changed. Under the knob the key hashes
/// each srcloc as its index in the sorted list of the function's distinct
/// srclocs (`sl_table`), the stored output carries the same indices
/// (`sl_encode`; an output srcloc that no input carries is not stored),
/// and a hit maps them back through this function's own list
/// (`sl_decode`). Sound because no pipeline step computes with a srcloc:
/// they copy one to a new instruction or group by equality (panicstub's
/// tails, in first-seen order), so a run on relabelled input is the
/// relabelled run. Cache configuration: not recorded, not keyed.
fn slrank_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| config().is("PLIRON_PIPECACHE_SLRANK", "1"));
    *ON
}

/// The raw bits of a stored srcloc (`RelSourceLoc` keeps them private).
fn sl_bits(r: cranelift_codegen::ir::RelSourceLoc) -> Option<u32> {
    (!r.is_default()).then(|| r.expand(cranelift_codegen::ir::SourceLoc::new(0)).bits())
}

/// The sorted distinct srclocs of a function on base 0, or `None` (no
/// srcloc, another base, or the knob off): then the key is absolute.
fn sl_table(f: &Function) -> Option<std::sync::Arc<Vec<u32>>> {
    if !slrank_on() || f.params.base_srcloc().bits() != 0 {
        return None;
    }
    let mut t: Vec<u32> = f.stencil.srclocs.values().filter_map(|&r| sl_bits(r)).collect();
    if t.is_empty() {
        return None;
    }
    t.sort_unstable();
    t.dedup();
    Some(std::sync::Arc::new(t))
}

/// `srclocs` with each id replaced by its index in `tab`; `None` when an
/// id is not in it.
fn sl_encode(
    srclocs: &cranelift_codegen::entity::SecondaryMap<cranelift_codegen::ir::Inst, cranelift_codegen::ir::RelSourceLoc>,
    tab: &[u32],
) -> Option<cranelift_codegen::entity::SecondaryMap<cranelift_codegen::ir::Inst, cranelift_codegen::ir::RelSourceLoc>> {
    let mut out = srclocs.clone();
    for r in out.values_mut() {
        if let Some(b) = sl_bits(*r) {
            let i = tab.binary_search(&b).ok()?;
            *r = cranelift_codegen::ir::RelSourceLoc::new(i as u32);
        }
    }
    Some(out)
}

/// The inverse of `sl_encode`; `None` when an index is out of range.
fn sl_decode(srclocs: &mut cranelift_codegen::entity::SecondaryMap<cranelift_codegen::ir::Inst, cranelift_codegen::ir::RelSourceLoc>, tab: &[u32]) -> Option<()> {
    for r in srclocs.values_mut() {
        if let Some(i) = sl_bits(*r) {
            *r = cranelift_codegen::ir::RelSourceLoc::new(*tab.get(i as usize)?);
        }
    }
    Some(())
}

/// `PLIRON_PIPECACHE_LABRANK=1`: the pipe key reads a `-Cdebuginfo=2`
/// function's value labels and variable slot keys by rank (`LabRank`).
fn labrank_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| config().is("PLIRON_PIPECACHE_LABRANK", "1"));
    *ON
}

/// A `-Cdebuginfo=2` function's CGU-numbered debug ids, sorted and
/// distinct: value labels (`pliron_ir_opt::dbg::Piece` ids, in
/// `values_labels` and `dbg_slots`) and variable slot keys (decl group +
/// 1, in `sized_stack_slots` and `dbg_slots`). An edit renumbers them in
/// every later function of its CGU, as it does srclocs (`sl_table`). As
/// with srclocs no step computes with them: they are copied, looked up and
/// compared (`clif-check slrank` checks it with a relabelling).
pub(crate) struct LabRank {
    lab: Vec<u32>,
    key: Vec<u64>,
}

/// How a function's debug ids enter the pipe key.
enum LabTable {
    /// None: the key is as it always was.
    Absolute,
    /// By rank.
    Rank(std::sync::Arc<LabRank>),
    /// Not expressible (an alias label, a label with a source location, or
    /// value labels with `PLIRON_PIPECACHE_LABRANK` off): no pipe tier.
    Skip,
}

fn lab_table(f: &Function, ds: &crate::dbglabel::DbgSlots) -> LabTable {
    lab_table_with(f, ds, labrank_on())
}

fn lab_table_with(f: &Function, ds: &crate::dbglabel::DbgSlots, on: bool) -> LabTable {
    use cranelift_codegen::ir::ValueLabelAssignments;
    let labelled = f.dfg.values_labels.is_some();
    if !on {
        return if labelled { LabTable::Skip } else { LabTable::Absolute };
    }
    let mut key: Vec<u64> = f.sized_stack_slots.values().filter_map(|d| d.key.map(|k| k.bits())).collect();
    if !labelled && key.is_empty() && ds.is_empty() {
        return LabTable::Absolute;
    }
    let mut lab: Vec<u32> = Vec::new();
    for a in f.dfg.values_labels.iter().flat_map(|vl| vl.values()) {
        match a {
            ValueLabelAssignments::Starts(st) => {
                for x in st {
                    if !x.from.is_default() {
                        return LabTable::Skip;
                    }
                    lab.push(x.label.as_u32());
                }
            }
            ValueLabelAssignments::Alias { .. } => return LabTable::Skip,
        }
    }
    for (&(k, _, _), ls) in ds {
        key.push(k);
        lab.extend_from_slice(ls);
    }
    lab.sort_unstable();
    lab.dedup();
    key.sort_unstable();
    key.dedup();
    LabTable::Rank(std::sync::Arc::new(LabRank { lab, key }))
}

impl LabRank {
    fn lab(&self, l: u32, enc: bool) -> Option<u32> {
        if enc {
            self.lab.binary_search(&l).ok().map(|i| i as u32)
        } else {
            self.lab.get(l as usize).copied()
        }
    }

    /// Ranks are kept off 0 (`StackSlotKey` 0 is not a key lowering makes).
    fn key(&self, k: u64, enc: bool) -> Option<u64> {
        if enc {
            self.key.binary_search(&k).ok().map(|i| i as u64 + 1)
        } else {
            self.key.get((k as usize).checked_sub(1)?).copied()
        }
    }

    /// Map `st`'s labels and slot keys to ranks (`enc`) or back. `None`
    /// when one is not in the table (or is an alias label); `st` is then
    /// partly mapped.
    fn map(&self, st: &mut FunctionStencil, enc: bool) -> Option<()> {
        use cranelift_codegen::ir::{ValueLabel, ValueLabelAssignments};
        if let Some(vl) = st.dfg.values_labels.as_mut() {
            for a in vl.values_mut() {
                match a {
                    ValueLabelAssignments::Starts(s) => {
                        for x in s.iter_mut() {
                            if !x.from.is_default() {
                                return None;
                            }
                            x.label = ValueLabel::from_u32(self.lab(x.label.as_u32(), enc)?);
                        }
                    }
                    ValueLabelAssignments::Alias { .. } => return None,
                }
            }
        }
        for d in st.sized_stack_slots.values_mut() {
            if let Some(k) = d.key {
                d.key = Some(cranelift_codegen::ir::StackSlotKey::new(self.key(k.bits(), enc)?));
            }
        }
        Some(())
    }

    /// `ds` by rank (for the key).
    fn slots(&self, ds: &crate::dbglabel::DbgSlots) -> Option<crate::dbglabel::DbgSlots> {
        let mut out = crate::dbglabel::DbgSlots::default();
        for (&(k, off, sz), ls) in ds {
            let ls: Option<Vec<u32>> = ls.iter().map(|&l| self.lab(l, true)).collect();
            out.insert((self.key(k, true)?, off, sz), ls?);
        }
        Some(out)
    }
}

/// In-process whole-pipeline tier (`PLIRON_MEMCACHE`, default off; `=1` on):
/// identical functions recur across CGUs in one compile — xcgu copies
/// and rustc's own shared-generic duplicates — and each otherwise
/// re-runs every step. Keys, variant matching and replay are exactly
/// the disk tier's. Entries are decoded `PipeVariant`s — a disk hit
/// promotes its freshly-decoded list and a mem-store blob could be
/// written to disk unchanged (not done: the disk tier stays opt-in).
/// Determinism is the disk tier's contract — a hit replays an output
/// produced from the same `(key, reads, ran)`, and parallel CGUs make
/// producer choice nondeterministic only over identical results.
// r[impl par.cache.mem]
fn mem_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| config().enabled("PLIRON_MEMCACHE") && !bisecting());
    *ON
}

/// Any cache tier on — callers can skip work (like symbol-table
/// construction) that only feeds cache keys.
pub fn cache_on() -> bool {
    enabled() || mem_on()
}

/// Cap on serialized bytes held in `MEM` (`PLIRON_MEMCACHE_MB`,
/// default 1 GiB). Storing blobs keeps the accounting exact; past the
/// cap new keys stop inserting — a partial cache is still a win, and a
/// miss only costs the lookup.
fn mem_cap() -> usize {
    static CAP: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        config()
            .get("PLIRON_MEMCACHE_MB")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1024)
            << 20
    });
    *CAP
}

/// One pipeline result or an in-flight computation of it. A copy in
/// CGU B that looks up while CGU A is still optimizing the same body
/// waits on `Pending` instead of recomputing — without this, parallel
/// CGUs would run the duplicates concurrently and never hit. Entries
/// are decoded `PipeVariant`s: postcard round-trips on this tier cost
/// more than the lookups save.
enum MemEnt {
    Pending(std::sync::Arc<Pending>),
    Ready(std::sync::Arc<Vec<PipeVariant>>),
}

/// `Open` while the claim's owner computes; `Done` once it published
/// (`Some`) or dropped without storing (`None` — waiters then produce
/// the result themselves).
enum Slot {
    Open,
    Done(Option<std::sync::Arc<Vec<PipeVariant>>>),
}

struct Pending {
    slot: std::sync::Mutex<Slot>,
    cv: std::sync::Condvar,
}

impl Pending {
    fn new() -> Self {
        Self {
            slot: std::sync::Mutex::new(Slot::Open),
            cv: std::sync::Condvar::new(),
        }
    }
}

static MEM: std::sync::LazyLock<std::sync::Mutex<rustc_hash::FxHashMap<[u8; 32], MemEnt>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(rustc_hash::FxHashMap::default()));
static MEM_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Returned by `pipeline_lookup` on a miss: while held this thread
/// owns the key's pending slot (`pend`, when it claimed one).
/// `pipeline_store` fills it; a drop without storing wakes waiters
/// with `None` so they compute for themselves — a dropped claim must
/// never leave a waiter asleep.
pub struct Claim {
    key: [u8; 32],
    pend: Option<std::sync::Arc<Pending>>,
    filled: bool,
    /// The input's srcloc table when the key is by rank (`sl_table`).
    sl: Option<std::sync::Arc<Vec<u32>>>,
    /// The input's debug id table when the key is by rank (`lab_table`).
    lr: Option<std::sync::Arc<LabRank>>,
}

impl Claim {
    /// No pending slot owned — used when a blob existed but no variant
    /// in it matched this run.
    fn bare(key: [u8; 32]) -> Self {
        Self {
            key,
            pend: None,
            filled: false,
            sl: None,
            lr: None,
        }
    }

    fn holding(key: [u8; 32], pend: std::sync::Arc<Pending>) -> Self {
        Self {
            key,
            pend: Some(pend),
            filled: false,
            sl: None,
            lr: None,
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.filled {
            return;
        }
        if let Some(p) = &self.pend {
            let mut s = p.slot.lock().unwrap_or_else(|e| e.into_inner());
            *s = Slot::Done(None);
            p.cv.notify_all();
        }
    }
}

/// Rough per-variant byte estimate for `MEM_BYTES` accounting —
/// decoded variants aren't measured exactly, and the cap only needs
/// to keep this tier bounded, not precise.
fn est_bytes(v: &PipeVariant) -> usize {
    let (st, params) = &v.func;
    1024 + 96 * st.dfg.num_insts()
        + 64 * (st.layout.blocks().count()
            + params.user_named_funcs().len()
            + v.derived.len()
            + v.facts.len())
        + 16 * v.ran.len()
}

/// The Ready variant list under `k`, if any — for merges on store.
fn mem_ready(k: &[u8; 32]) -> Option<std::sync::Arc<Vec<PipeVariant>>> {
    match MEM.lock().ok()?.get(k) {
        Some(MemEnt::Ready(v)) => Some(v.clone()),
        _ => None,
    }
}

/// Insert a Ready variant list under `k` if it fits the byte cap.
/// Retention only — waiters must already have been fed by `mem_fill`.
fn mem_retain(k: [u8; 32], vs: std::sync::Arc<Vec<PipeVariant>>) {
    let Ok(mut m) = MEM.lock() else {
        return;
    };
    let old = match m.get(&k) {
        Some(MemEnt::Ready(v)) => v.iter().map(est_bytes).sum::<usize>(),
        _ => 0,
    };
    let new: usize = vs.iter().map(est_bytes).sum();
    let cur = MEM_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    if cur + new > old + mem_cap() {
        // Over cap: keep nothing new — later lookups just miss.
        if matches!(m.get(&k), Some(MemEnt::Pending(_))) {
            m.remove(&k);
        }
        return;
    }
    if new >= old {
        MEM_BYTES.fetch_add(new - old, std::sync::atomic::Ordering::Relaxed);
    } else {
        MEM_BYTES.fetch_sub(old - new, std::sync::atomic::Ordering::Relaxed);
    }
    m.insert(k, MemEnt::Ready(vs));
}

/// Wake the pending slot's waiters with `vs`, then retain it.
fn mem_fill(k: [u8; 32], t: &std::sync::Arc<Pending>, vs: Vec<PipeVariant>) {
    let vs = std::sync::Arc::new(vs);
    {
        let mut s = t.slot.lock().unwrap_or_else(|e| e.into_inner());
        *s = Slot::Done(Some(vs.clone()));
    }
    t.cv.notify_all();
    mem_retain(k, vs);
}

/// Per-position declared symbol for every `UserExternalName` in
/// `params`, `None` for non-namespace-0 names (data objects rebound
/// positionally). An empty vec means `params.user_named_funcs()` is
/// empty (no external names to remap). `None` means a namespace-0
/// function name could not be resolved in `p.uen_syms` — the variant
/// is unshareable and must not be published: its raw indices belong to
/// this module's numbering alone.
fn uen_names(
    p: &Pipe,
    params: &FunctionParameters,
) -> Option<Vec<Option<String>>> {
    let ufs = params.user_named_funcs();
    if ufs.is_empty() {
        return Some(Vec::new());
    }
    let canon = crate::namecanon::Canon::of(p.fname);
    ufs.values()
        .map(|n| {
            if n.namespace != 0 {
                // Non-zero namespaces (ns1 data objects, etc.) must still
                // emit a slot so `uen_remaps` rebinds them positionally
                // instead of falling into the `names.is_empty()` fast path
                // when a data-only function has empty `p.uen_syms`.
                Some(None)
            } else {
                // Canonicalized like the keys: a hit compares these
                // against the consumer's equally-canonicalized symbols,
                // so the crate disambiguator's rename can't break the
                // remap either. The remap installs the consumer's REAL
                // symbols — emitted objects are unaffected.
                p.uen_syms
                    .get(&n.index)
                    .map(|s| canon.apply(s).into_owned())
                    .map(Some)
            }
        })
        .collect()
}

/// Resolve the producer's `UserExternalName` FuncId indices into this
/// module's numbering. `names` is the variant's per-position symbol
/// list; an empty list means verbatim (valid only when this pipe has
/// no table either). Every namespace-0 name must resolve here —
/// outputs reference a subset of the input's declared callees, so a
/// failure means the numbering differs and the variant is unusable.
/// Returns the `(ref, name)` pairs to install.
// r[impl par.cache.remap]
fn uen_remaps<'x>(
    p: &Pipe,
    params: &'x FunctionParameters,
    names: &[Option<String>],
) -> Option<Vec<(UserExternalNameRef, cranelift_codegen::ir::UserExternalName)>> {
    if names.is_empty() {
        // Verbatim variants carry no remap table and are sound ONLY when
        // the output references no external names at all (neither
        // namespace-0 functions nor namespace!=0 data objects).
        // Checking `p.uen_syms.is_empty()` allowed data-only functions
        // (empty `uen_syms`, non-empty `ns1`) to replay raw producer
        // `DataId`s across CGUs (`wild data ref dataid76 ns1` ICE on
        // `rust-html-rewriter`, or silent wrong-data miscompiles).
        let ok = params.user_named_funcs().is_empty();
        if !ok {
            log("uen-fail-verbatim");
        }
        return ok.then(Vec::new);
    }
    if names.len() != params.user_named_funcs().len() {
        log("uen-fail-len");
        return None;
    }
    // Stored names are canonical (producer side); match them against
    // this module's symbols canonicalized the same way. Producer and
    // consumer of a hit are the same logical function, so both strip
    // the same disambiguator — the comparison is exact either way, and
    // canonicalization is injective (namecanon.rs), so a canonical
    // match identifies exactly one real symbol.
    // The positional remap needs the input's table aligned with the
    // producer's. Same logical function inserts its references in the
    // same order, so a length mismatch means this hit is not for this
    // input — refuse it.
    let input = &p.clctx.func.params;
    if input.user_named_funcs().len() != params.user_named_funcs().len() {
        log("uen-fail-inputlen");
        return None;
    }
    let canon = crate::namecanon::Canon::of(p.fname);
    params
        .user_named_funcs()
        .iter()
        .zip(names)
        .zip(input.user_named_funcs().values())
        .map(|(((uref, n), sym), cn)| {
            if n.namespace != 0 {
                // Positional rebind: the consumer's own same-position
                // entry — exactly the object an uncached compile of
                // this input would reference. Content equality per
                // position is pinned by the pipe key (`uen_key` hashes
                // the bytes of every content-known namespace!=0 entry),
                // so the rebinding is semantics-transparent; unlike the
                // raw indices, positions survive module renumbering
                // across edits. Require exact namespace equality so
                // distinct non-zero namespaces can never cross-bind.
                if cn.namespace != n.namespace {
                    log(&format!(
                        "uen-fail-ns out=ns{}:{} in=ns{}:{}",
                        n.namespace, n.index, cn.namespace, cn.index
                    ));
                    return None;
                }
                return Some((uref, cn.clone()));
            }
            if cn.namespace != 0 {
                log(&format!(
                    "uen-fail-ns out=ns0:{} in=ns{}:{}",
                    n.index, cn.namespace, cn.index
                ));
                return None;
            }
            let sym = sym.as_ref()?;
            let (&idx, _) = p
                .uen_syms
                .iter()
                .find(|(_, s)| canon.apply(s).as_ref() == sym.as_str())?;
            Some((
                uref,
                UserExternalName {
                    namespace: 0,
                    index: idx,
                },
            ))
        })
        .collect()
}

/// `UserExternalName` for hashing: namespace-0 indices are
/// module-local FuncIds — substitute the declared symbol so identical
/// bodies in different CGUs key alike. Without a table the raw index
/// stands in; table-less contexts only see verbatim variants anyway.
/// The symbol is canonicalized (`Canon`) so the local crate's
/// disambiguator — which renames with `-Cmetadata`/crate name,
/// not with the code — doesn't key.
#[derive(Hash)]
enum UKey<'x> {
    Sym(std::borrow::Cow<'x, str>),
    Raw(u32, u32),
    /// Namespace!=0 with known content (`const_tables`): keyed by the
    /// bytes, so the key survives module-local index shifts across
    /// edits. Identity questions can't arise for the hit's output —
    /// the remap rebinds positionally to the consumer's own entries.
    Data(u32, &'x [u8]),
    /// Namespace!=0 without known content: keyed by namespace alone.
    /// Passes cannot observe anything about an opaque data object
    /// beyond reference identity (only `memcmpk`/`bytescan` read data,
    /// and they go through `const_tables` — the `Data` arm), and
    /// reference identity is structural: two references compare equal
    /// iff they share a table position, which the positional sequence
    /// preserves. The object itself is whatever the consumer's input
    /// names at that position — the remap rebinds to it. Keying the
    /// raw module-local index instead made every key in the module
    /// move when an unrelated edit renumbered the data objects
    /// (measured 2026-12-16: one atomic-load edit, 0/2002 hits).
    Opaque(u32),
}

fn uen_key<'x>(
    n: &cranelift_codegen::ir::UserExternalName,
    p: &'x Pipe,
    canon: &'x crate::namecanon::Canon,
) -> UKey<'x> {
    if n.namespace == 0 {
        if let Some(sym) = p.uen_syms.get(&n.index) {
            return UKey::Sym(canon.apply(sym));
        }
    } else if n.namespace != 0 {
        if let Some(bytes) = p.const_tables.get(&n.index) {
            return UKey::Data(n.namespace, bytes);
        }
        return UKey::Opaque(n.namespace);
    }
    UKey::Raw(n.namespace, n.index)
}

fn dir() -> Option<&'static Path> {
    // Both inputs are process-fixed record-excluded cache knobs; the
    // fallback allocates a PathBuf per call otherwise.
    static DIR: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        config()
            .get("PLIRON_CACHE_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".cache/pliron-steps")))
    });
    DIR.as_deref()
}

pub(crate) fn log(what: &str) {
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::stepcache", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stepcache", "stepcache {what}")
        };
    }
}

/// `PLIRON_MCLOGFN=1`: hit/miss rows carry the function name and size —
/// measures which functions the cache actually dedups.
fn log_fn(what: &str, p: &Pipe) {
    if crate::config::env_is("PLIRON_MCLOGFN", "1") {
        pliron_cfg::trace(what, p.clctx.func.dfg.num_insts() as f64, p.fname);
    }
}

/// The cache-key hasher: 256 bits from two xxh3-128 streams with
/// different seeds. A collision is correctness (a wrong hit substitutes
/// another function's output), so the key stays wide; it need not resist
/// an adversary, because every hashed byte is the compiler's own
/// function state, never input crafted to collide. Two 128-bit streams
/// cost about 0.3 instructions a byte. SHA-256 cost about 20 on a host
/// without SHA instructions (i7-7700: 15.3G of polars_core's
/// 2,022G was its software rounds). Lengths are framed by the callers,
/// as before (`stencil_hash` writes the buffer's length ahead of it).
pub struct Sha(xxhash_rust::xxh3::Xxh3, xxhash_rust::xxh3::Xxh3);

impl Sha {
    pub fn new() -> Self {
        Sha(
            xxhash_rust::xxh3::Xxh3::with_seed(0x9e37_79b9_7f4a_7c15),
            xxhash_rust::xxh3::Xxh3::with_seed(0xc2b2_ae3d_27d4_eb4f),
        )
    }
    pub fn finish32(&self) -> [u8; 32] {
        let mut r = [0u8; 32];
        r[..16].copy_from_slice(&self.0.digest128().to_le_bytes());
        r[16..].copy_from_slice(&self.1.digest128().to_le_bytes());
        r
    }
}

impl Hasher for Sha {
    fn finish(&self) -> u64 {
        unreachable!("the key hasher has no 64-bit finish")
    }
    fn write(&mut self, bytes: &[u8]) {
        // Counting gated on PLIRON_MCPROF through a once-read latch —
        // the hit path can't afford a config lookup per write.
        static PROF: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| crate::config::env_is("PLIRON_MCPROF", "1"));
        if *PROF {
            HK_HASHBYTES.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            HK_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.0.update(bytes);
        self.1.update(bytes);
    }
}

/// Maps are iterated in nondeterministic order; hash each entry
/// separately, sort, then fold so iteration order can't split keys.
// r[impl par.det.order]
fn seq_hash<I: Hash>(h: &mut Sha, items: impl IntoIterator<Item = I>) {
    let mut es: Vec<u64> = items
        .into_iter()
        .map(|e| {
            let mut x = FxHasher::default();
            e.hash(&mut x);
            x.finish()
        })
        .collect();
    es.sort_unstable();
    (es.len() as u64).hash(h);
    for e in es {
        e.hash(h);
    }
}

/// Serialize-then-hash for the stencil: the derive-`Hash` walk feeds
/// sha2 in ~4-byte writes (18.9M writes for 81MB on the syn graph —
/// per-write overhead dominated key cost). Postcard serializes at
/// memcpy speed into one contiguous buffer, then hashes in a single
/// write. Coverage is unchanged: serde derives visit every field
/// (no `serde(skip)` in the tree), serialization fidelity is already
/// load-bearing — the cache stores and replays outputs through the
/// same bytes — and keys are content addresses, so a scheme change
/// costs one invalidation, never correctness. The length prefix keeps
/// the frame self-delimiting.
pub(crate) fn stencil_hash(h: &mut Sha, st: &FunctionStencil) {
    // The serialization buffer is reused across functions (thread-
    // local): a fresh `to_allocvec` per function is malloc/free churn
    // on the hit path's hottest walk. `to_extend` appends at memcpy
    // speed into the retained capacity; the key bytes are identical
    // either way (same serializer, same bytes).
    thread_local! {
        static SER_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let ok = SER_BUF.with(|cell| {
        let buf = std::mem::take(&mut *cell.borrow_mut());
        match postcard::to_extend(st, buf) {
            Ok(buf) => {
                (buf.len() as u64).hash(h);
                h.write(&buf);
                let mut buf = buf;
                buf.clear();
                *cell.borrow_mut() = buf;
                true
            }
            Err(_) => false,
        }
    });
    // Alloc-flavor serialization is infallible in practice; if it
    // ever fails, fall back to the semantic walk under a
    // discriminant so the schemes can never share a key.
    if !ok {
        0xFFu8.hash(h);
        st.hash(h);
    }
}

/// Hash the whole mutable pipeline state: stencil + `params` +
/// `derived`. `params` is walked (`PrimaryMap` order is stable), not
/// serialized: its internal `HashMap` serializes in per-process-random
/// order, which would make keys differ across runs. `derived` is in
/// the chain because a step can rewrite it without touching the
/// function — downstream steps must not hit a variant produced for
/// different facts.
fn state_hash(p: &Pipe) -> [u8; 32] {
    let mut h = Sha::new();
    stencil_hash(&mut h, &p.clctx.func.stencil);
    let params = &p.clctx.func.params;
    params.base_srcloc().hash(&mut h);
    let canon = crate::namecanon::Canon::of(p.fname);
    for name in params.user_named_funcs().values() {
        uen_key(name, p, &canon).hash(&mut h);
    }
    seq_hash(&mut h, p.derived.iter().map(|(a, b)| (a, *b)));
    let r = h.finish32();
    if crate::config::env_is("PLIRON_CACHE_KEYDBG", "1") {
        let mut hs = Sha::new();
        p.clctx.func.stencil.hash(&mut hs);
        let sh: [u8; 32] = hs.finish32();
        // Component-wise stencil decomposition: which part moves across
        // codegen-unit shapes (cross-shape hit-rate hunt 2026-12-16).
        let st = &p.clctx.func.stencil;
        let comp = |name: &str, f: &dyn Fn(&mut Sha)| {
            let mut h = Sha::new();
            f(&mut h);
            let b: [u8; 32] = h.finish32();
            format!(
                "{name}{}",
                b.iter()
                    .take(6)
                    .map(|x| format!("{x:02x}"))
                    .collect::<String>()
            )
        };
        let parts = [
            comp("sig=", &|h: &mut Sha| st.signature.hash(h)),
            comp("gv=", &|h: &mut Sha| st.global_values.hash(h)),
            comp("dfg=", &|h: &mut Sha| st.dfg.hash(h)),
            comp("layout=", &|h: &mut Sha| st.layout.hash(h)),
            comp("srclocs=", &|h: &mut Sha| st.srclocs.hash(h)),
            comp("sizedslots=", &|h: &mut Sha| st.sized_stack_slots.hash(h)),
        ]
        .join(" ");
        log(&format!("stencildbg {} {}", p.fname, parts));
        let mut hu = Sha::new();
        let mut urows = Vec::new();
        for name in params.user_named_funcs().values() {
            let k = uen_key(name, p, &canon);
            urows.push(format!(
                "u{}:{}={}",
                name.namespace,
                name.index,
                match &k {
                    UKey::Sym(s) => format!("sym:{}", &s[..s.len().min(60)]),
                    UKey::Raw(ns, i) => format!("raw:{ns}:{i}"),
                    UKey::Data(ns, b) => format!("data:{ns}:{}", b.len()),
                    UKey::Opaque(ns) => format!("opaque:{ns}"),
                }
            ));
            k.hash(&mut hu);
        }
        if !urows.is_empty() {
            log(&format!("uendbg {} [{}]", p.fname, urows.join(" ")));
        }
        let uh: [u8; 32] = hu.finish32();
        let mut hd = Sha::new();
        seq_hash(&mut hd, p.derived.iter().map(|(a, b)| (a, *b)));
        let dh: [u8; 32] = hd.finish32();
        let hx = |b: &[u8; 32]| {
            b.iter()
                .take(8)
                .map(|x| format!("{x:02x}"))
                .collect::<String>()
        };
        log(&format!(
            "curdbg {} stencil={} srcloc={:?} uen={} derived={}",
            p.fname,
            hx(&sh),
            params.base_srcloc(),
            hx(&uh),
            hx(&dh)
        ));
    }
    r
}

/// The previous step's output hash is this step's input hash; the
/// first cached step hashes the post-`FnLower` state once per function.
fn cur_hash(p: &Pipe, an: &mut Analysis) -> [u8; 32] {
    if let Some(h) = an.clif_hash {
        return h;
    }
    let h = state_hash(p);
    an.clif_hash = Some(h);
    h
}

/// Canonical representative for each `Ptr<BasicBlock>` region label a
/// Pipe's fact maps can observe. Copies of one body in different CGUs
/// hold different arena indices for identical structures, so raw ptr
/// bits must never reach the input hash — `seq_hash`'s order-free
/// fold covers map order, not entry content. Every region referenced
/// by `block_region`/`scoped`/`operand_frozen` gets a sequential rep
/// in canonical first-seen order (layout blocks, then insts, then
/// values); their `region_parent` ancestors get
/// `(seed rep << 20 | depth)`, min over all seed walks — order-free,
/// so `ColMap`'s raw-ordinal iteration can't leak in either.
/// `region_parent` is only ever queried by `.get` chain from a
/// referenced region (licm/loadfwd `in_region`), so entries
/// unreachable from those regions are unobservable and must not be
/// keyed: copies carry region trees iropt shaped differently, and the
/// unreachable residue is exactly what differs.
// r[impl par.det.no-addr]
fn region_reps(
    p: &Pipe,
) -> FxHashMap<pliron::context::Ptr<pliron::basic_block::BasicBlock>, u64> {
    let mut rep: FxHashMap<_, u64> = FxHashMap::default();
    let seed = |rep: &mut FxHashMap<_, u64>, r| {
        if !rep.contains_key(&r) {
            let n = rep.len() as u64;
            rep.insert(r, n);
        }
    };
    for b in p.clctx.func.stencil.layout.blocks() {
        if let Some(&r) = p.block_region.get(&b) {
            seed(&mut rep, r);
        }
    }
    let mut sc: Vec<_> = p.scoped.iter().collect();
    sc.sort_by_key(|(i, _)| i.index());
    for (_, &r) in sc {
        seed(&mut rep, r);
    }
    let mut of: Vec<_> = p.operand_frozen.iter().collect();
    of.sort_by_key(|(v, _)| v.index());
    for (_, es) in of {
        for (_, r) in es {
            seed(&mut rep, *r);
        }
    }
    let mut rnn: Vec<_> = p.region_nn.iter().collect();
    rnn.sort_by_key(|(v, _)| v.index());
    for (_, rs) in rnn {
        for &r in rs {
            seed(&mut rep, r);
        }
    }
    let seeds: Vec<_> = rep.iter().map(|(&k, &v)| (k, v)).collect();
    for (r, base) in seeds {
        let mut cur = r;
        for d in 1u64..(1 << 20) {
            let Some(&par) = p.region_parent.get(cur) else {
                break;
            };
            if par == cur {
                break;
            }
            let cand = (base << 20) | d;
            if rep.get(&par).is_none_or(|&x| x > cand) {
                rep.insert(par, cand);
            }
            cur = par;
        }
    }
    rep
}

/// Hash every mutable `Pipe` fact table read by steps (`nonnull`, `frozen`,
/// `noalias`, `scoped_na`, `deref`, `operand_frozen`, `vfacts`). Shared by
/// `fn_inputs` and `step_state_hash` so intra-pipeline mutations (e.g.
/// `pipeline.rs:3384-3392`, `carry_one`) never miss invalidation.
fn hash_mutable_facts(
    h: &mut Sha,
    p: &Pipe,
    rep_of: &dyn Fn(&pliron::context::Ptr<pliron::basic_block::BasicBlock>) -> u64,
) {
    seq_hash(h, p.nonnull.iter());
    seq_hash(h, p.frozen.iter());
    seq_hash(h, p.noalias.iter());
    seq_hash(h, p.scoped_na.iter());
    seq_hash(h, p.deref.iter());
    seq_hash(
        h,
        p.operand_frozen.iter().map(|(v, es)| {
            (
                v.index(),
                es.iter().map(|(x, r)| (*x, rep_of(r))).collect::<Vec<_>>(),
            )
        }),
    );
    seq_hash(
        h,
        p.vfacts
            .range
            .iter()
            .map(|(&v, &(bits, s, e))| (v.index(), bits, s, e)),
    );
    seq_hash(
        h,
        p.vfacts
            .nw
            .iter()
            .map(|(&v, nw)| (v.index(), nw.bits, nw.op, nw.args[0].index(), nw.args[1].index())),
    );
    seq_hash(
        h,
        p.vfacts.gep_nuw.iter().map(|(&v, g)| {
            (
                v.index(),
                g.args[0].index(),
                g.args[1].index(),
                g.const_off,
                g.scaled_off.map(|(idx, s)| (idx.index(), s)),
            )
        }),
    );
}

/// Everything a step can observe besides the function: the FnLower
/// fact maps plus target/config fields. Hashed once per function.
fn fn_inputs(p: &Pipe, an: &mut Analysis) -> [u8; 32] {
    fn_inputs_with(p, an, None)
}

/// [`fn_inputs`] with `dbg_slots` in place of `p.dbg_slots` (by rank,
/// `LabRank::slots`). Not memoized then: `an.fnh` is the step tier's, on
/// absolute ids.
fn fn_inputs_with(p: &Pipe, an: &mut Analysis, dbg_slots: Option<&crate::dbglabel::DbgSlots>) -> [u8; 32] {
    if dbg_slots.is_none()
        && let Some(h) = an.fnh
    {
        return h;
    }
    let reps = region_reps(p);
    let rep_of = |r: &pliron::context::Ptr<pliron::basic_block::BasicBlock>| -> u64 {
        reps.get(r).copied().unwrap_or(1 << 63 | r.ord() as u64)
    };
    let mut h = Sha::new();
    // `vfacts` and the six mutable `Pipe` fact tables are hashed via a
    // shared helper so `fn_inputs` and `step_state_hash` never drift.
    hash_mutable_facts(&mut h, p, &rep_of);
    seq_hash(
        &mut h,
        p.scoped.iter().map(|(i, r)| (i.index(), rep_of(r))),
    );
    seq_hash(&mut h, p.invariant.iter());
    seq_hash(&mut h, p.nowrite.iter());
    seq_hash(&mut h, p.call_frozen.iter());
    seq_hash(
        &mut h,
        p.block_region.iter().map(|(b, r)| (b.index(), rep_of(r))),
    );
    // Only the reachable ancestor graph is observable (see
    // `region_reps`) — a rep'd key's parent is rep'd by construction.
    // Walk `reps` (the function's own regions) sorted by ordinal instead
    // of scanning/sorting the whole CGU's `region_parent` table per fn.
    let mut rkeys: Vec<_> = reps.keys().copied().collect();
    rkeys.sort_unstable_by_key(|k| k.ord());
    seq_hash(
        &mut h,
        rkeys
            .into_iter()
            .filter_map(|k| p.region_parent.get(k).map(|v| (rep_of(&k), rep_of(v)))),
    );
    seq_hash(&mut h, p.lifetimes.iter());
    seq_hash(&mut h, p.nocap.iter().map(|(&k, &v)| (k, v)));
    seq_hash(&mut h, p.nounwind.iter());
    seq_hash(&mut h, p.wclean.iter().map(|&(i, a)| (i.index(), a)));
    seq_hash(
        &mut h,
        p.region_nn
            .iter()
            .map(|(&v, rs)| (v.index(), rs.iter().map(|r| rep_of(r)).collect::<Vec<_>>())),
    );
    seq_hash(&mut h, p.edge_kills.iter());
    seq_hash(&mut h, p.prof.iter());
    // Steps can observe the function's identity: `tailrec` matches
    // self-calls on `func_id`, `loopidiom` refuses libcall-named
    // `fname`s. The self-call's `UserExternalName` already hashes by
    // symbol (`uen_key`), so `func_id`'s module-local numbering only
    // splits otherwise-identical keys — `fname` is what must not
    // change hands: two stencils may be identical across functions and
    // a hit must never replay a decision made for a different self.
    // Canonicalized: rustc's crate disambiguator in the mangling
    // renames with `-Cmetadata`/crate name but carries no meaning a
    // step can act on —
    // name *identity* is preserved exactly (see namecanon.rs).
    crate::namecanon::Canon::of(p.fname).apply(p.fname).hash(&mut h);
    (
        p.tcfg.default_call_conv,
        p.tcfg.pointer_width,
        p.tcfg.page_size_align_log2,
    )
        .hash(&mut h);
    // R10 audit: step bodies read `p.flags` directly (`keep_dbg_slots`,
    // `loopvec`, `Loadfwd`, `Dse`, `slot_dse`, `indvars`), not only `Gate::ok`.
    crate::pipeline::flags_key(p.flags).hash(&mut h);
    // `p.unopt` keys *which* steps run like the flag fields — a dead-
    // candidate fn must not replay a full-pipeline variant nor publish
    // one (uncached output would diverge either way).
    p.target.hash(&mut h);
    (p.simd, p.cmp64, p.has_eh, p.dump, p.verify_full, p.unopt).hash(&mut h);
    // `dbg_slots` is read by `slotprom` (pipeline.rs): `-g` vs non-`-g`
    // builds sharing a disk cache must not collide.
    seq_hash(
        &mut h,
        dbg_slots.unwrap_or(p.dbg_slots).iter().map(|(&k, v)| (k, v.as_slice())),
    );
    // Steps invoke `p.isa` directly (`egraph_pass`, `eliminate_unreachable_code`,
    // `memcmpk` endianness): pin both ISA-independent and ISA-dependent flags.
    // The flags' text is the same for every function of an ISA: format
    // it once a thread, keyed on the flags' own bytes (`PartialEq`).
    thread_local! {
        static FLAGS_TXT: std::cell::RefCell<Option<(cranelift_codegen::settings::Flags, String)>> =
            const { std::cell::RefCell::new(None) };
    }
    FLAGS_TXT.with(|c| {
        let mut c = c.borrow_mut();
        let f = p.isa.flags();
        if c.as_ref().is_none_or(|(k, _)| k != f) {
            *c = Some((f.clone(), f.to_string()));
        }
        c.as_ref().unwrap().1.hash(&mut h);
    });
    p.isa.isa_flags_hash_key().hash(&mut h);
    (p.isa.endianness() == cranelift_codegen::ir::Endianness::Little).hash(&mut h);
    // Data-object bytes a step can fold from are pinned in `cur_hash`
    // instead: `uen_key` content-keys every namespace!=0 reference that
    // has `const_tables` bytes, positionally. (Pinned there 2026-12-16:
    // keying them here *by index* made every key in the module move when
    // an unrelated edit shifted data-object numbering.)
    let r = h.finish32();
    if dbg_slots.is_none() {
        an.fnh = Some(r);
    }
    r
}

// r[impl par.cache.layout]
pub(crate) fn file_path(kind: &str, k: &[u8; 32]) -> Option<PathBuf> {
    let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
    Some(dir()?.join(kind).join(&hex[..2]).join(format!("{hex}.bin")))
}

// ---------------------------------------------------------------------
// Eviction (`PLIRON_STEPCACHE_MB`, default 2048, `0` = uncapped): the
// disk cache is LRU by file mtime — hits touch their file — and capped
// across every tree combined (`reads` too). Eviction needs no coordination with
// readers or writers: every IO/serde failure already degrades to a
// miss, so a deleted file is simply a future miss, and a concurrent
// evictor can never break correctness. The scan runs at most once per
// process (triggered by the first store) and is rate-limited across
// processes by the `.evictscan` marker — a cargo build invokes rustc
// per crate, and one synchronous scan a minute is plenty for a soft
// cap.

fn evict_cap() -> usize {
    static CAP: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        config()
            .get("PLIRON_STEPCACHE_MB")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(2048)
            << 20
    });
    *CAP
}

/// Cooldown for LRU mtime refreshes on cache hits: eviction orders files
/// across builds, so skipping `set_modified` when a file was written or
/// refreshed within the last hour avoids per-hit APFS metadata writes and
/// duplicate `open()` syscalls while keeping LRU ordering intact.
const TOUCH_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(3600);

/// Best-effort mtime refresh — the LRU input eviction reads. Failure
/// (locking, permissions) is fine: the file merely ages.
pub(crate) fn touch(p: &Path) {
    if let Ok(m) = std::fs::metadata(p)
        && let Ok(mt) = m.modified()
        && std::time::SystemTime::now()
            .duration_since(mt)
            .is_ok_and(|d| d < TOUCH_COOLDOWN)
    {
        return;
    }
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(p) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// Read `p` once, returning `(bytes, needs_touch)` so cache hits check
/// mtime on the already-open file descriptor instead of doing a second
/// `open()` / `metadata()` syscall.
fn read_with_mtime_check(p: &Path) -> Option<(Vec<u8>, bool)> {
    use std::io::Read;
    let mut f = std::fs::File::open(p).ok()?;
    let meta = f.metadata().ok();
    let needs_touch = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .is_some_and(|mt| {
            std::time::SystemTime::now()
                .duration_since(mt)
                .is_ok_and(|d| d >= TOUCH_COOLDOWN)
        });
    let cap = meta.map_or(0, |m| m.len() as usize);
    let mut buf = Vec::with_capacity(cap.saturating_add(1));
    f.read_to_end(&mut buf).ok()?;
    Some((buf, needs_touch))
}

fn walk_files(d: &Path, out: &mut Vec<(PathBuf, u64, std::time::SystemTime)>) {
    let Ok(rd) = std::fs::read_dir(d) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_files(&p, out);
        } else if let Ok(m) = e.metadata() {
            out.push((
                p,
                m.len(),
                m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            ));
        }
    }
}

pub(crate) fn evict_scan() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let cap = evict_cap();
        if cap == 0 {
            return;
        }
        let Some(root) = dir() else {
            return;
        };
        let marker = root.join(".evictscan");
        if let Ok(m) = std::fs::metadata(&marker)
            && let Ok(mt) = m.modified()
            && mt.elapsed().map(|e| e.as_secs() < 60).unwrap_or(false)
        {
            return;
        }
        // Synchronous: rustc processes are short-lived, so a detached
        // thread would die with the process mid-scan and eviction would
        // never complete in a real cargo build. The cost is bounded by
        // the cross-process rate limit — one scan a minute no matter
        // how many rustc invocations the build spawns.
        let mut files = Vec::new();
        walk_files(&root.join("pipe"), &mut files);
        walk_files(&root.join("step"), &mut files);
        walk_files(&root.join("code"), &mut files);
        walk_files(&root.join("cgu"), &mut files);
        // The read sets pipe variants name (`read_set_publish`): small,
        // but a set's digest covers every knob name a run read, so each
        // backend build that adds a knob writes new ones. Left out of the
        // scan until 2026-12-25 they were never evicted (one agent
        // host: 421k files, 4.6 GB, past a 2 GB cap). A set is touched
        // when a store publishes it and when a lookup reads it, so a
        // live one is as young as its newest variant; an evicted one
        // makes its variants miss.
        walk_files(&root.join("reads"), &mut files);
        let total: u64 = files.iter().map(|f| f.1).sum();
        if total <= cap as u64 {
            let _ = std::fs::write(&marker, b"");
            return;
        }
        files.sort_by_key(|f| f.2);
        // Evict to 80% of the cap — hysteresis, so a workload at
        // the boundary doesn't scan-delete-scan every minute.
        let target = cap as u64 * 4 / 5;
        let (mut remaining, mut evicted) = (total, 0usize);
        for (p, sz, _) in &files {
            if remaining <= target {
                break;
            }
            if std::fs::remove_file(p).is_ok() {
                remaining -= sz;
                evicted += 1;
            }
        }
        log(&format!(
            "evict {evicted} files, {}MB -> {}MB (cap {}MB)",
            total >> 20,
            remaining >> 20,
            cap >> 20
        ));
        let _ = std::fs::write(&marker, b"");
    });
}

fn load<T: for<'de> Deserialize<'de>>(p: &PathBuf) -> Vec<T> {
    std::fs::read(p)
        .ok()
        .and_then(|b| postcard::from_bytes::<Vec<T>>(&b).ok())
        .unwrap_or_default()
}

fn store<T: Serialize>(path: &PathBuf, variants: &[T]) {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
        && let Ok(blob) = postcard::to_allocvec(variants)
    {
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("entry");
        let tmp = parent.join(format!("{name}.{}.{seq}.tmp", std::process::id()));
        if std::fs::write(&tmp, &blob).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    // Writes are the growth events — the first one per process arms the
    // (rate-limited, backgrounded) eviction scan.
    evict_scan();
}

/// What a recorded read's key holds in this process.
fn cur_read(k: &str) -> Option<&'static str> {
    if k == VENDOR_FP_KEY { vendor_fp() } else { config().get(k) }
}

// r[impl par.cache.read-set]
fn reads_ok(reads: &[(String, Option<String>)]) -> bool {
    reads
        .iter()
        .all(|(k, v)| cur_read(k) == v.as_deref())
}

// ---------------------------------------------------------------------
// Interned read sets of the pipe tier. A variant names its reads by the
// digest of the sorted pairs; the pairs live once per digest, in memory
// for sets this process made and in `reads/<digest>.bin` for the disk
// tier. Whether a digest's reads hold is decided once per process.

static RS_DIGEST: std::sync::LazyLock<std::sync::Mutex<FxHashMap<u64, [u8; 32]>>> =
    std::sync::LazyLock::new(Default::default);
type Pairs = std::sync::Arc<[(&'static str, Option<&'static str>)]>;
static RS_PAIRS: std::sync::LazyLock<std::sync::Mutex<FxHashMap<[u8; 32], Pairs>>> =
    std::sync::LazyLock::new(Default::default);
static RS_OK: std::sync::LazyLock<std::sync::Mutex<FxHashMap<[u8; 32], bool>>> =
    std::sync::LazyLock::new(Default::default);
static RS_WRITTEN: std::sync::LazyLock<std::sync::Mutex<rustc_hash::FxHashSet<[u8; 32]>>> =
    std::sync::LazyLock::new(Default::default);

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The digest of a closed read frame: sha256 of its sorted pairs, once
/// per distinct set.
fn read_set_digest(set: &crate::config::ReadSet) -> [u8; 32] {
    if let Some(d) = lock(&RS_DIGEST).get(&set.id) {
        return *d;
    }
    let mut h = Sha::new();
    "pliron-readset-v1".hash(&mut h);
    set.pairs.len().hash(&mut h);
    for (k, v) in set.pairs.iter() {
        k.hash(&mut h);
        v.hash(&mut h);
    }
    let d: [u8; 32] = h.finish32();
    lock(&RS_DIGEST).insert(set.id, d);
    lock(&RS_PAIRS).entry(d).or_insert_with(|| set.pairs.clone());
    d
}

/// Put a digest's pairs on disk (once per digest per process; a file
/// already there is kept).
fn read_set_publish(d: &[u8; 32]) {
    if !lock(&RS_WRITTEN).insert(*d) {
        return;
    }
    let Some(path) = file_path("reads", d) else { return };
    if path.exists() {
        touch(&path);
        return;
    }
    let Some(pairs) = lock(&RS_PAIRS).get(d).cloned() else { return };
    let owned: Vec<(String, Option<String>)> =
        pairs.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect();
    store(&path, &owned);
}

/// The pairs of a digest: made in this process, or read from disk.
fn read_set_pairs(d: &[u8; 32]) -> Option<Vec<(String, Option<String>)>> {
    if let Some(p) = lock(&RS_PAIRS).get(d) {
        return Some(p.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect());
    }
    let path = file_path("reads", d)?;
    let (bytes, stale) = read_with_mtime_check(&path)?;
    let v = postcard::from_bytes::<Vec<(String, Option<String>)>>(&bytes).ok()?;
    if stale {
        touch(&path);
    }
    Some(v)
}

/// Do a digest's reads equal this process's configuration? A digest whose
/// pairs cannot be found holds nothing; that answer is not kept, since a
/// run in this process may make the set later.
fn read_set_ok(d: &[u8; 32]) -> bool {
    if let Some(&ok) = lock(&RS_OK).get(d) {
        return ok;
    }
    let Some(v) = read_set_pairs(d) else { return false };
    let ok = reads_ok(&v);
    lock(&RS_OK).insert(*d, ok);
    ok
}

/// Apply a cached func+derived to the pipe, mirroring `clctx.clear`'s
/// reset of the context's cached analyses.
fn apply_func(
    p: &mut Pipe,
    func: (FunctionStencil, FunctionParameters),
    derived: &[(Value, Value)],
) {
    let name = p.clctx.func.name.clone();
    p.clctx.func = Function {
        name,
        stencil: func.0,
        params: func.1,
    };
    p.clctx.cfg = ControlFlowGraph::new();
    p.clctx.domtree = DominatorTree::new();
    p.clctx.loop_analysis = LoopAnalysis::new();
    *p.derived = derived.iter().copied().collect::<VMap<_>>();
    p.seed_derived_bits();
}

// ---------------------------------------------------------------------
// Whole-pipeline entries.

/// The pipeline key covers the input state plus the custom pipeline
/// list (`PLIRON_PIPELINE`) — everything else is captured by variants.
/// Also addresses the function's step file.
// r[impl par.cache.key]
fn pipe_key(p: &mut Pipe, an: &mut Analysis, rk: Rk<'_>) -> [u8; 32] {
    let mut h = Sha::new();
    env!("PLIRON_BUILD_ID").hash(&mut h);
    let t0 = crate::pipeline::hk_t0();
    let fnh = match rk.lr.and_then(|r| r.slots(p.dbg_slots)) {
        Some(ds) => {
            "labrank".hash(&mut h);
            fn_inputs_with(p, an, Some(&ds))
        }
        None => fn_inputs(p, an),
    };
    crate::pipeline::hk_add(&crate::pipeline::HK_FNH, t0);
    let t1 = crate::pipeline::hk_t0();
    let mut sl_ranked = rk.sl.and_then(|t| sl_encode(&p.clctx.func.stencil.srclocs, t));
    let cur = if sl_ranked.is_some() || rk.lr.is_some() {
        // The state hash with srclocs and debug ids by rank. Not
        // `an.clif_hash`: the step chain (`PLIRON_STEPENTRIES`) stays on
        // absolute ids.
        let st = &mut p.clctx.func.stencil;
        let saved = rk.lr.map(|_| {
            (st.dfg.values_labels.clone(), st.sized_stack_slots.values().map(|d| d.key).collect::<Vec<_>>())
        });
        let lab_ok = rk.lr.is_none_or(|r| r.map(st, true).is_some());
        if let Some(r) = sl_ranked.as_mut() {
            std::mem::swap(&mut st.srclocs, r);
        }
        let c = state_hash(p);
        let st = &mut p.clctx.func.stencil;
        if let Some(r) = sl_ranked.as_mut() {
            std::mem::swap(&mut st.srclocs, r);
            "slrank".hash(&mut h);
        }
        if let Some((vl, keys)) = saved {
            st.dfg.values_labels = vl;
            for (d, k) in st.sized_stack_slots.values_mut().zip(keys) {
                d.key = k;
            }
        }
        // A table built from this very function maps all of it; if not,
        // the absolute hash under its own tag still names this function.
        if lab_ok { c } else { "rankfail".hash(&mut h); cur_hash(p, an) }
    } else {
        cur_hash(p, an)
    };
    crate::pipeline::hk_add(&crate::pipeline::HK_CUR, t1);
    fnh.hash(&mut h);
    cur.hash(&mut h);
    config().pipeline.hash(&mut h);
    let key = h.finish32();
    // `PLIRON_CACHE_KEYDBG=1` (measurement-only): per-component key
    // rows, so a surprise invalidation diffs to the component that
    // moved instead of being guessed at.
    if crate::config::env_is("PLIRON_CACHE_KEYDBG", "1") {
        let hx = |b: &[u8; 32]| b.iter().take(8).map(|x| format!("{x:02x}")).collect::<String>();
        pliron_cfg::trace(
            "keydbg",
            0.0,
            &format!("{} fnh={} cur={} key={}", p.fname, hx(&fnh), hx(&cur), hx(&key)),
        );
    }
    key
}

/// The rank tables a pipe key and its entry are written with.
#[derive(Clone, Copy)]
struct Rk<'a> {
    sl: Option<&'a [u32]>,
    lr: Option<&'a LabRank>,
}

pub enum PipeLookup {
    Hit,
    Miss(Claim),
    Off,
}

/// Install a variant's `(stencil, params)` into `p`, remapping the
/// stored `FuncId` indices into this module's numbering. `false` when
/// it can't be expressed here — nothing has been applied then.
fn apply_named(
    p: &mut Pipe,
    func: (FunctionStencil, FunctionParameters),
    derived: &[(Value, Value)],
    names: &[Option<String>],
) -> bool {
    let Some(remaps) = uen_remaps(p, &func.1, names) else {
        return false;
    };
    apply_func(p, func, derived);
    for (uref, n) in remaps {
        p.clctx.func.params.reset_user_func_name(uref, n);
    }
    true
}

/// Replay the variant matching this run's step list and env reads.
/// Shared by the mem and disk tiers (the disk tier decodes first).
fn pipe_apply(
    p: &mut Pipe,
    variants: &[PipeVariant],
    ran: &[&str],
    rk: Rk<'_>,
) -> bool {
    let Some(v) = variants
        .iter()
        .find(|v| v.ran.iter().map(String::as_str).eq(ran.iter().copied()) && read_set_ok(&v.rs))
    else {
        // Measurement instrumentation (2026-12-03, hotpatch scoping): which
        // half of the variant match failed. Tracing-only, no behavior change.
        if let Some(v0) = variants.first() {
            if !v0.ran.iter().map(String::as_str).eq(ran.iter().copied()) {
                log("pipe-apply-fail-ran");
                log_fn("pipe-apply-fail-ran", p);
            } else if let Some((k, want, got)) = read_set_pairs(&v0.rs)
                .unwrap_or_default()
                .iter()
                .find(|(k, v)| cur_read(k) != v.as_deref())
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.clone().unwrap_or_else(|| "<unset>".into()),
                        cur_read(k).unwrap_or("<unset>").to_string(),
                    )
                })
            {
                log(&format!("pipe-apply-fail-reads {k} stored={want} now={got}"));
                log_fn("pipe-apply-fail-reads", p);
            } else {
                log("pipe-apply-fail-multi");
                log_fn("pipe-apply-fail-multi", p);
            }
        } else {
            log("pipe-apply-fail-empty");
        }
        return false;
    };
    dbgfn_hash("decoded", p.fname, &v.func);
    let mut func = v.func.clone();
    if let Some(t) = rk.sl
        && sl_decode(&mut func.0.srclocs, t).is_none()
    {
        log("pipe-apply-fail-srcloc");
        return false;
    }
    if let Some(r) = rk.lr
        && r.map(&mut func.0, false).is_none()
    {
        log("pipe-apply-fail-labels");
        return false;
    }
    if !apply_named(p, func, &v.derived, &v.names) {
        log("pipe-apply-fail-uen");
        log_fn("pipe-apply-fail-uen", p);
        return false;
    }
    if crate::env_get("PLIRON_CACHE_DBGFN").is_some_and(|s| p.fname.contains(s)) {
        let f = (p.clctx.func.stencil.clone(), p.clctx.func.params.clone());
        dbgfn_hash("applied", p.fname, &f);
    }
    for &(d, w) in &v.facts {
        crate::pipeline::carry_one(p, d, w);
    }
    v.stats.apply(p.stats);
    crate::config::bisect_skip(v.draws);
    true
}

/// Try to replay a whole cached pipeline. Returns a `Claim` on a miss
/// so `pipeline_store` can publish under the same key (and wake any
/// waiters); the input hash must be captured before any step mutates
/// the function.
pub fn pipeline_lookup(p: &mut Pipe, an: &mut Analysis) -> PipeLookup {
    if !enabled() && !mem_on() {
        return PipeLookup::Off;
    }
    let lr = match lab_table(&p.clctx.func, p.dbg_slots) {
        LabTable::Absolute => None,
        LabTable::Rank(r) => Some(r),
        LabTable::Skip => {
            log("pipe-skip-labels");
            return PipeLookup::Off;
        }
    };
    let sl = sl_table(&p.clctx.func);
    let rk = Rk { sl: sl.as_deref().map(Vec::as_slice), lr: lr.as_deref() };
    match lookup_inner(p, an, rk) {
        PipeLookup::Miss(mut c) => {
            c.sl = sl;
            c.lr = lr;
            PipeLookup::Miss(c)
        }
        r => r,
    }
}

fn lookup_inner(p: &mut Pipe, an: &mut Analysis, rk: Rk<'_>) -> PipeLookup {
    struct G(Option<std::time::Instant>, &'static std::sync::atomic::AtomicU64);
    impl Drop for G {
        fn drop(&mut self) {
            if let Some(t) = self.0 {
                self.1.fetch_add(
                    t.elapsed().as_nanos() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
    }
    let _g = G(
        crate::config::env_is("PLIRON_MCPROF", "1").then(std::time::Instant::now),
        &crate::pipeline::MC_LOOKUP_T,
    );
    let k = pipe_key(p, an, rk);
    an.pk = Some(k);
    if crate::env_get("PLIRON_CACHE_DBGFN").is_some() {
        CUR_KEY.with(|c| {
            *c.borrow_mut() = k.iter().take(8).map(|x| format!("{x:02x}")).collect()
        });
    }
    let ran: Vec<&str> = crate::pipeline::selected(p, true)
        .iter()
        .map(|s| s.name)
        .collect();
    // `PLIRON_CACHE_NOHIT` (bisect-only): keys, stores and read-recording
    // stay fully active, but lookups never apply — a corruption that
    // persists here lives in the production path, not hit replay.
    static NOHIT: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::config::env_is("PLIRON_CACHE_NOHIT", "1"));
    if *NOHIT {
        log("pipe-nohit-skip");
        return PipeLookup::Miss(Claim::bare(k));
    }
    if mem_on() {
        enum Got {
            Ready(std::sync::Arc<Vec<PipeVariant>>),
            Wait(std::sync::Arc<Pending>),
            Mine(std::sync::Arc<Pending>),
        }
        let got = {
            let mut m = MEM.lock().unwrap_or_else(|e| e.into_inner());
            match m.get(&k) {
                Some(MemEnt::Ready(v)) => Got::Ready(v.clone()),
                Some(MemEnt::Pending(t)) => Got::Wait(t.clone()),
                None => {
                    let t = std::sync::Arc::new(Pending::new());
                    m.insert(k, MemEnt::Pending(t.clone()));
                    Got::Mine(t)
                }
            }
        };
        match got {
            Got::Ready(v) => {
                let ta = crate::pipeline::hk_t0();
                let ok = pipe_apply(p, &v, &ran, rk);
                crate::pipeline::hk_add(&crate::pipeline::HK_APPLY, ta);
                if ok {
                    log("mem-pipe-hit");
                    log_fn("mem-pipe-hit", p);
                    crate::pipeline::HK_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return PipeLookup::Hit;
                }
                // Decoded but no variant matched this run's step list
                // or reads — the run produces; its store merges in.
                log("pipe-miss");
                log_fn("pipe-miss-variant", p);
                return PipeLookup::Miss(Claim::bare(k));
            }
            Got::Wait(t) => {
                let done = {
                    let mut s = t.slot.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        match &*s {
                            Slot::Open => {
                                s = t.cv.wait(s).unwrap_or_else(|e| e.into_inner())
                            }
                            Slot::Done(r) => break r.clone(),
                        }
                    }
                };
                match done {
                    Some(v) => {
                        if pipe_apply(p, &v, &ran, rk) {
                            log("mem-pipe-hit");
                            log_fn("mem-pipe-hit-wait", p);
                            return PipeLookup::Hit;
                        }
                        log("pipe-miss");
                        log_fn("pipe-miss-variant", p);
                        return PipeLookup::Miss(Claim::bare(k));
                    }
                    // Producer dropped without storing — take over as
                    // the producer for later lookups.
                    None => {
                        let t = std::sync::Arc::new(Pending::new());
                        if let Ok(mut m) = MEM.lock() {
                            m.insert(k, MemEnt::Pending(t.clone()));
                        }
                        log("pipe-miss");
                        log_fn("pipe-miss-reclaim", p);
                        return PipeLookup::Miss(Claim::holding(k, t));
                    }
                }
            }
            Got::Mine(t) => {
                // The disk tier may still hold it from another process.
                let disk_hit = (|| {
                    if !enabled() {
                        return None;
                    }
                    let path = file_path("pipe", &k)?;
                    let tr = crate::pipeline::hk_t0();
                    let (bytes, stale) = read_with_mtime_check(&path)?;
                    crate::pipeline::hk_add(&crate::pipeline::HK_READ, tr);
                    let td = crate::pipeline::hk_t0();
                    let vs = postcard::from_bytes::<Vec<PipeVariant>>(&bytes).ok()?;
                    crate::pipeline::hk_add(&crate::pipeline::HK_DECODE, td);
                    let ta = crate::pipeline::hk_t0();
                    let ok = pipe_apply(p, &vs, &ran, rk);
                    crate::pipeline::hk_add(&crate::pipeline::HK_APPLY, ta);
                    ok.then_some((vs, path, stale))
                })();
                if let Some((vs, path, stale)) = disk_hit
                {
                    mem_fill(k, &t, vs);
                    if stale {
                        touch(&path);
                    }
                    log("pipe-hit");
                    crate::pipeline::HK_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return PipeLookup::Hit;
                }
                log("pipe-miss");
                log_fn("pipe-miss-new", p);
                return PipeLookup::Miss(Claim::holding(k, t));
            }
        }
    }
    // Disk tier only (`PLIRON_STEPCACHE` on, mem off).
    let disk_hit = (|| {
        if !enabled() {
            return None;
        }
        let path = file_path("pipe", &k)?;
        let tr = crate::pipeline::hk_t0();
        let (bytes, stale) = read_with_mtime_check(&path)?;
        crate::pipeline::hk_add(&crate::pipeline::HK_READ, tr);
        let td = crate::pipeline::hk_t0();
        let vs = postcard::from_bytes::<Vec<PipeVariant>>(&bytes).ok()?;
        crate::pipeline::hk_add(&crate::pipeline::HK_DECODE, td);
        let ta = crate::pipeline::hk_t0();
        let ok = pipe_apply(p, &vs, &ran, rk);
        crate::pipeline::hk_add(&crate::pipeline::HK_APPLY, ta);
        ok.then_some((path, stale))
    })();
    if let Some((path, stale)) = disk_hit
    {
        if stale {
            touch(&path);
        }
        log("pipe-hit");
        crate::pipeline::HK_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return PipeLookup::Hit;
    }
    log("pipe-miss");
    PipeLookup::Miss(Claim::bare(k))
}

/// Store a whole-pipeline variant after a real run. `before` is the
/// stats snapshot taken before the pipeline ran; `ran` is the list of
/// step names that ran. Fills the claim's pending slot (waking
/// waiters) and merges the variant into the key's blob on both tiers.
pub fn pipeline_store(
    claim: &mut Claim,
    p: &Pipe,
    before: &Stats,
    reads: crate::config::ReadSet,
    draws: u64,
    ran: impl Iterator<Item = &'static str>,
) {
    struct G(Option<std::time::Instant>);
    impl Drop for G {
        fn drop(&mut self) {
            if let Some(t) = self.0 {
                crate::pipeline::MC_STORE_T
                    .fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    let _g = G(crate::config::env_is("PLIRON_MCPROF", "1").then(std::time::Instant::now));
    let k = claim.key;
    let mut variant = PipeVariant {
        rs: read_set_digest(&reads),
        ran: ran.map(str::to_string).collect(),
        func: (p.clctx.func.stencil.clone(), p.clctx.func.params.clone()),
        derived: p.derived.iter().map(|(a, b)| (a, *b)).collect(),
        facts: p.carry_log.clone(),
        stats: StatDelta::delta(before, p.stats),
        draws,
        names: Vec::new(),
    };
    // The symbol table is what lets a variant cross module numbering —
    // the disk tier needs it exactly like the mem tier. `None` means a
    // name couldn't be resolved: the variant's indices belong to this
    // module alone and it must not publish anywhere (a verbatim disk
    // variant can never apply to a function with callees anyway —
    // storing it only wasted bytes). The claim then drops unfilled and
    // any waiter computes for itself, which is correct.
    let Some(names) = uen_names(p, &variant.func.1) else {
        log("pipe-store-unresolvable");
        return;
    };
    variant.names = names;
    if let Some(t) = &claim.sl {
        match sl_encode(&variant.func.0.srclocs, t) {
            Some(e) => variant.func.0.srclocs = e,
            None => {
                log("pipe-store-srcloc");
                return;
            }
        }
    }
    if let Some(r) = &claim.lr
        && r.map(&mut variant.func.0, true).is_none()
    {
        log("pipe-store-labels");
        return;
    }
    dbgfn_hash("store", p.fname, &variant.func);
    if mem_on() {
        let mut variants: Vec<PipeVariant> =
            mem_ready(&k).map(|v| v.as_ref().clone()).unwrap_or_default();
        match variants
            .iter_mut()
            .find(|v| v.rs == variant.rs && v.ran == variant.ran)
        {
            Some(v) => *v = variant.clone(),
            None => variants.push(variant.clone()),
        }
        claim.filled = true;
        match &claim.pend {
            Some(t) => mem_fill(k, t, variants),
            None => mem_retain(k, std::sync::Arc::new(variants)),
        }
    }
    if enabled()
        && let Some(path) = file_path("pipe", &k)
    {
        read_set_publish(&variant.rs);
        let mut variants: Vec<PipeVariant> = load(&path);
        match variants
            .iter_mut()
            .find(|v| v.rs == variant.rs && v.ran == variant.ran)
        {
            Some(v) => *v = variant,
            None => variants.push(variant),
        }
        store(&path, &variants);
    }
}

// ---------------------------------------------------------------------
// Per-step entries. The step file loads lazily on the first cached
// step's lookup (skipped entirely on a pipe hit) and is written once
// by `flush` if any step stored.

fn stepfile<'x>(an: &'x mut Analysis) -> Option<&'x mut Vec<StepEntry>> {
    if an.stepfile.is_none() {
        let path = file_path("step", &an.pk?)?;
        // Read = in use this compile. (A pipe hit never reaches here,
        // so step files of pipe-hit functions age out first — correct
        // LRU for the dominant warm-compile case.)
        touch(&path);
        an.stepfile = Some(load(&path));
    }
    an.stepfile.as_mut()
}

/// Try to replay a cached step result. Returns the step's `k` on a hit.
fn step_entries_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| config().is("PLIRON_STEPENTRIES", "1"));
    *ON
}

/// Hash the mutable per-step state for `PLIRON_STEPENTRIES=1`: covers
/// `state_hash(p)` plus intra-pipeline mutations (`site_facts`,
/// `slots_merged`, `since_reap`, `lifetimes`, `edge_kills`) that an
/// earlier step's variant flip can alter even when the stencil matches.
fn step_state_hash(p: &Pipe) -> [u8; 32] {
    let mut h = Sha::new();
    state_hash(p).hash(&mut h);
    (p.slots_merged, p.since_reap).hash(&mut h);
    seq_hash(
        &mut h,
        p.site_facts
            .nonnull
            .iter()
            .map(|(&v, ss)| {
                let mut pts: Vec<(bool, u32)> = ss
                    .iter()
                    .map(|pp| match pp {
                        cranelift_codegen::ir::ProgramPoint::Inst(i) => (false, i.index() as u32),
                        cranelift_codegen::ir::ProgramPoint::Block(b) => (true, b.index() as u32),
                    })
                    .collect();
                pts.sort_unstable();
                (v.index(), pts)
            }),
    );
    seq_hash(
        &mut h,
        p.site_facts
            .derived
            .iter()
            .map(|(&v, ds)| {
                let mut pts: Vec<(u32, bool, u32)> = ds
                    .iter()
                    .map(|&(base, pp)| match pp {
                        cranelift_codegen::ir::ProgramPoint::Inst(i) => {
                            (base.index() as u32, false, i.index() as u32)
                        }
                        cranelift_codegen::ir::ProgramPoint::Block(b) => {
                            (base.index() as u32, true, b.index() as u32)
                        }
                    })
                    .collect();
                pts.sort_unstable();
                (v.index(), pts)
            }),
    );
    seq_hash(&mut h, p.lifetimes.iter());
    seq_hash(&mut h, p.edge_kills.iter());
    let reps = region_reps(p);
    let rep_of = |r: &pliron::context::Ptr<pliron::basic_block::BasicBlock>| -> u64 {
        reps.get(r).copied().unwrap_or(1 << 63 | r.ord() as u64)
    };
    hash_mutable_facts(&mut h, p, &rep_of);
    h.finish32()
}

pub fn lookup(p: &mut Pipe, s: &Step, an: &mut Analysis) -> Option<usize> {
    if !enabled() || !step_entries_on() {
        return None;
    }
    let cur = step_state_hash(p);
    let (func, names, derived, facts, stats, out_hash, k) = {
        let ent = stepfile(an)?
            .iter()
            .find(|e| e.step == s.name && e.in_hash == cur)?;
        let v = ent.variants.iter().find(|v| reads_ok(&v.reads))?;
        (
            v.func.clone(),
            v.names.clone(),
            v.derived.clone(),
            v.facts.clone(),
            v.stats,
            v.out_hash,
            v.k,
        )
    };
    if let Some(func) = func {
        if !apply_named(p, func, &derived, &names) {
            return None;
        }
    } else {
        *p.derived = derived.iter().copied().collect::<VMap<_>>();
        p.seed_derived_bits();
    }
    for (d, w) in &facts {
        crate::pipeline::carry_one(p, *d, *w);
    }
    stats.apply(p.stats);
    an.clif_hash = Some(out_hash);
    p.dump(s.name);
    Some(k)
}

/// `PLIRON_*` knobs vendored Cranelift reads with `std::env` (or its own
/// memos) inside our pipeline steps: the egraph rules (`opts.rs`), the
/// elaborator (`egraph/`) and the `Context` passes steps call
/// (`context.rs`). Those reads never reach `pliron_cfg`, so a cache window
/// records the knobs here; a few of them affect only the compile path, and
/// recording those only makes a key finer. `tests/stepcache_knobs.rs`
/// checks the list against the vendored sources.
pub const VENDOR_KNOBS: &[&str] = &[
    "PLIRON_A64_DIV_NONZERO",
    "PLIRON_A64_TST_SHIFT",
    "PLIRON_ADD_REASSOC_DOM",
    "PLIRON_AFFINE_SELECT",
    "PLIRON_AMODESPLIT",
    "PLIRON_AMODESPLIT_MAX",
    "PLIRON_ARGREMAT",
    "PLIRON_BAND_NEGBOOL",
    "PLIRON_BITMUX",
    "PLIRON_BUMPHOIST",
    "PLIRON_BUMPHOIST_ADD",
    "PLIRON_BUMPHOIST_CURSOR",
    "PLIRON_BUMPHOIST_FOLD",
    "PLIRON_BUMPHOIST_HOIST",
    "PLIRON_BUMPHOIST_INLOOP",
    "PLIRON_BUMPHOIST_LOOPONLY",
    "PLIRON_BUMPHOIST_REMAT",
    "PLIRON_BURR_SCHED",
    "PLIRON_COMPILE_EGRAPH",
    "PLIRON_CONSTSINK_OLD",
    "PLIRON_CONSTSINK_V",
    "PLIRON_CONST_JOIN_THREAD",
    "PLIRON_CSCLONE",
    "PLIRON_CSEDGE",
    "PLIRON_CSMOVE",
    "PLIRON_DEDUP_ADJ_ALU",
    "PLIRON_DERIVED_LOOPPARAM",
    "PLIRON_DUPPARAM",
    "PLIRON_EDGECONST",
    "PLIRON_EGRAPH_RULES",
    "PLIRON_EGSAFE_I128",
    "PLIRON_EGSAFE_LIVE",
    "PLIRON_ELABHOT",
    "PLIRON_ELABKEEP",
    "PLIRON_ELABKEEP_C2",
    "PLIRON_ELABKEEP_EXACT",
    "PLIRON_ELABKEEP_ADDR",
    "PLIRON_ELAB_CONST_HOIST",
    "PLIRON_ELABKEEP_FC",
    "PLIRON_ELABKEEP_LD",
    "PLIRON_ELABKEEP_SIB",
    "PLIRON_ELABKEEP_SYM",
    "PLIRON_ELABKEEP_SYMLIM",
    "PLIRON_ELABKEEP_SYMU",
    "PLIRON_ELABKEEP_VCONST",
    "PLIRON_ELABKEEP_WIDE",
    "PLIRON_ELABLOOPS",
    "PLIRON_ELABPOP",
    "PLIRON_EXITCONST",
    "PLIRON_EXITPOST",
    "PLIRON_EXIT_OFFPARAM",
    "PLIRON_FCMPFOLD",
    "PLIRON_FMUL1",
    "PLIRON_GUARD_HOIST",
    "PLIRON_JOIN_PROJ",
    "PLIRON_JOIN_PROJ_SUBMASK",
    "PLIRON_JOIN_SHIFT_UNPACK",
    "PLIRON_LASTUSE",
    "PLIRON_LATCH_EQ_INV",
    "PLIRON_LATCH_EQ_SHIFT",
    "PLIRON_LFTR_KEEP",
    "PLIRON_LOADREMAT",
    "PLIRON_LOADREMAT_DIST",
    "PLIRON_LOAD_INTERLEAVE",
    "PLIRON_LOWBITS",
    "PLIRON_LUCALLX",
    "PLIRON_LUCARRY",
    "PLIRON_MASKZX",
    "PLIRON_MERGE_JMP_BLOCKS",
    "PLIRON_MINCMP",
    "PLIRON_MULHI_ONEUSE",
    "PLIRON_NARROW_BAND_CSE",
    "PLIRON_NEGNOT",
    "PLIRON_NULLSEL",
    "PLIRON_REDUCE_PUSH_ONEUSE",
    "PLIRON_POSTOPT",
    "PLIRON_BAND_EQ_BIT",
    "PLIRON_BOOL_NE_XOR",
    "PLIRON_A64_LOADSINK_POST",
    "PLIRON_I128_BAND_UEXT",
    "PLIRON_I128_CONST_SHIFT",
    "PLIRON_PRECOMPILE",
    "PLIRON_REMATCALL",
    "PLIRON_REMATLOOP",
    "PLIRON_PREIDX",
    "PLIRON_REMATSINK",
    "PLIRON_REMAT_CARRIED",
    "PLIRON_REMAT_SADDR",
    "PLIRON_REMAT_SADDR_IDX",
    "PLIRON_ROTVAR",
    "PLIRON_SHIFT_NEG",
    "PLIRON_SELECT_ZERO_EQ",
    "PLIRON_SHRINKWRAP",
    "PLIRON_SHRINKWRAP_COLD",
    "PLIRON_SHRINKWRAP_FNS",
    "PLIRON_SHRINKWRAP_LEAF",
    "PLIRON_SHRINKWRAP_MAXLIVEIN",
    "PLIRON_SHRINKWRAP_PREHEAD",
    "PLIRON_SHRINKWRAP_RETCALL",
    "PLIRON_SLOT_BYTEFWD",
    "PLIRON_SLOT_BYTEFWD_POST",
    "PLIRON_STEPSINK",
    "PLIRON_SUBSUME_USES",
    "PLIRON_SW_SRET",
    "PLIRON_TSTMASK",
    "PLIRON_UEXT32_ALU",
    "PLIRON_VNOT",
    "PLIRON_VSELECT_MASK",
    "PLIRON_X64_ADDRPARAM",
    "PLIRON_X64_ATOMFREE",
    "PLIRON_X64_ATOMIC_AMODE",
    "PLIRON_X64_ATOMIC_SUB_IMM",
    "PLIRON_X64_BOR_SHL_LEA",
    "PLIRON_X64_BT_SYM",
    "PLIRON_X64_CAS_FLAGS",
    "PLIRON_X64_CONST_EDGE",
    "PLIRON_X64_EXIT_CONST",
    "PLIRON_X64_FCVT_INRANGE",
    "PLIRON_X64_FCVT_UWIDEN",
    "PLIRON_X64_JT_BRANCH",
    "PLIRON_X64_MULHILO",
    "PLIRON_X64_POPCNT_SSSE3",
    "PLIRON_X64_SELADD_IMM",
    "PLIRON_X64_SELCARRY_MEM",
    "PLIRON_X64_SWITCH_PRETEST",
    "PLIRON_X64_TLS_FS",
    "PLIRON_X64_TWOADDR_ACCUM",
    "PLIRON_X64_TWOADDR_DEFBLK",
    "PLIRON_X64_VROTR_PSHUFB",
    "PLIRON_X64_ZEXT_UEXT32",
    "PLIRON_XORSEL",
    "PLIRON_XREDUCE",
];

/// The recorded read that stands for all of `VENDOR_KNOBS`: one entry
/// per window instead of seventy.
const VENDOR_FP_KEY: &str = "PLIRON_VENDOR_KNOBS#";

/// `VENDOR_KNOBS` that are set, as `K=V;..` (`None`: none is set).
fn vendor_fp() -> Option<&'static str> {
    static FP: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        let s: String = VENDOR_KNOBS
            .iter()
            .filter_map(|k| config().get(k).map(|v| format!("{k}={v};")))
            .collect();
        (!s.is_empty()).then_some(s)
    });
    FP.as_deref()
}

/// Record `VENDOR_KNOBS` in the open read windows.
pub fn record_vendor_knobs() {
    pliron_cfg::record_value(VENDOR_FP_KEY, vendor_fp());
}

/// Run the step for real, recording its env reads and appending the
/// variant to the in-memory step file (written back by `flush`).
pub fn compute(p: &mut Pipe, s: &Step, an: &mut Analysis) -> usize {
    if !enabled() || !step_entries_on() {
        return (s.run)(p, an);
    }
    let in_hash = step_state_hash(p);
    let st_in = state_hash(p);
    let before = p.stats.clone();
    let cmark = p.carry_log.len();
    let armed = reads_begin();
    record_vendor_knobs();
    let k = (s.run)(p, an);
    let reads = reads_take();
    if !armed {
        return k; // nested window — reads unattributable, don't store.
    }
    let out_hash = step_state_hash(p);
    let st_out = state_hash(p);
    an.clif_hash = Some(out_hash);
    let func =
        (st_out != st_in).then(|| (p.clctx.func.stencil.clone(), p.clctx.func.params.clone()));
    // A stored func needs its user names resolvable; `None` from
    // `uen_names` means they aren't — this variant can't publish.
    let Some(names) = (match &func {
        Some((_, params)) => uen_names(p, params),
        None => Some(Vec::new()),
    }) else {
        return k;
    };
    let variant = Variant {
        reads: reads.into_iter().collect(),
        out_hash,
        func,
        derived: p.derived.iter().map(|(a, b)| (a, *b)).collect(),
        facts: p.carry_log[cmark..].to_vec(),
        stats: StatDelta::delta(&before, p.stats),
        names,
        k,
    };
    let Some(file) = stepfile(an) else {
        return k;
    };
    match file
        .iter_mut()
        .find(|e| e.step == s.name && e.in_hash == in_hash)
    {
        Some(e) => match e.variants.iter_mut().find(|v| v.reads == variant.reads) {
            Some(v) => *v = variant,
            None => e.variants.push(variant),
        },
        None => file.push(StepEntry {
            step: s.name.to_string(),
            in_hash,
            variants: vec![variant],
        }),
    }
    an.stepfile_dirty = true;
    k
}

/// Write the step file back if any step stored. Called at pipeline end.
pub fn flush(an: &mut Analysis) {
    if crate::config::env_is("PLIRON_MCPROF", "1") {
        mcprof_line();
    }
    if !an.stepfile_dirty {
        return;
    }
    if let (Some(k), Some(file)) = (an.pk, an.stepfile.take())
        && let Some(path) = file_path("step", &k)
    {
        store(&path, &file);
    }
}

/// `PLIRON_CACHE_DBGFN=<substring>`: hash-trace a function's
/// stencil+params through store/decode/apply — each stage logs its
/// postcard bytes hash so a corruption localizes to exactly one stage.
thread_local! {
    static CUR_KEY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn dbgfn_hash(what: &str, fname: &str, func: &(FunctionStencil, FunctionParameters)) {
    let Some(sel) = crate::env_get("PLIRON_CACHE_DBGFN") else { return };
    if !fname.contains(sel) {
        return;
    }
    let h = |b: &[u8]| -> String {
        let d = sha2::Sha256::digest(b);
        d.iter().take(8).map(|x| format!("{x:02x}")).collect()
    };
    let sb = postcard::to_allocvec(&func.0).unwrap_or_default();
    // Deterministic params fingerprint: the positional table +
    // base_srcloc. The inverted map is derivable and its postcard
    // order is HashMap-noise, so it is excluded — noiseless hashes
    // make store/apply comparisons meaningful.
    let mut pbv = Vec::new();
    pbv.extend_from_slice(&(func.1.base_srcloc().bits() as u64).to_le_bytes());
    for (uref, uen) in func.1.user_named_funcs().iter() {
        pbv.extend_from_slice(&(uref.index() as u64).to_le_bytes());
        pbv.extend_from_slice(&(uen.namespace as u64).to_le_bytes());
        pbv.extend_from_slice(&(uen.index as u64).to_le_bytes());
    }
    let pb = &pbv[..];
    let hex: String = pb.iter().map(|x| format!("{x:02x}")).collect();
    let khex = CUR_KEY.with(|c| c.borrow().clone());
    pliron_cfg::trace(
        &format!(
            "dbgfncache-{what} key={khex} stencil={}/{} params={}/{} hex={hex}",
            sb.len(),
            h(&sb),
            pb.len(),
            h(&pb)
        ),
        0.0,
        fname,
    );
    if what == "store" {
        // Round-trip fidelity probe: decode the bytes we are about to
        // publish and re-serialize. Byte equality proves the postcard
        // round-trip is lossless for exactly the data being cached;
        // any loss localizes to stencil vs params by the halves.
        let both = postcard::to_allocvec(func).unwrap_or_default();
        if let Ok(back) = postcard::from_bytes::<(FunctionStencil, FunctionParameters)>(&both) {
            let sb2 = postcard::to_allocvec(&back.0).unwrap_or_default();
            let pb2 = postcard::to_allocvec(&back.1).unwrap_or_default();
            pliron_cfg::trace(
                &format!(
                    "dbgfncache-roundtrip stencil={}/{} params={}/{}",
                    sb2.len(),
                    h(&sb2),
                    pb2.len(),
                    h(&pb2)
                ),
                0.0,
                fname,
            );
        } else {
            pliron_cfg::trace("dbgfncache-roundtrip decode-failed", 0.0, fname);
        }
    }
}

/// The one-line cumulative MCPROF report — printed by flush on the
/// miss path and directly after a hit (which never reaches flush).
pub(crate) fn mcprof_line() {
    let g = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "mcprof {} lookup={}ms store={}ms record={}x hits={} fnh={}ms cur={}ms read={}ms decode={}ms apply={}ms hashbytes={} writes={}",
        std::process::id(),
        g(&crate::pipeline::MC_LOOKUP_T) / 1_000_000,
        g(&crate::pipeline::MC_STORE_T) / 1_000_000,
        pliron_cfg::RECORD_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        g(&crate::pipeline::HK_HITS),
        g(&crate::pipeline::HK_FNH) / 1_000_000,
        g(&crate::pipeline::HK_CUR) / 1_000_000,
        g(&crate::pipeline::HK_READ) / 1_000_000,
        g(&crate::pipeline::HK_DECODE) / 1_000_000,
        g(&crate::pipeline::HK_APPLY) / 1_000_000,
        g(&HK_HASHBYTES),
        g(&HK_WRITES),
    );
    let top: Vec<String> = pliron_cfg::record_keys_top()
        .into_iter()
        .take(25)
        .map(|(k, n)| format!("{k}={n}"))
        .collect();
    eprintln!("mcprof-keys {} {}", std::process::id(), top.join(" "));
    eprintln!(
        "mcprof-pre {} instregion={}ms scoped={}ms entrykills={}ms",
        std::process::id(),
        g(&crate::pipeline::HK_INSTREGION) / 1_000_000,
        g(&crate::pipeline::HK_SCOPED) / 1_000_000,
        g(&crate::pipeline::HK_ENTRYKILLS) / 1_000_000,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{FnFlags, Stats};
    use cranelift_codegen::Context;
    use cranelift_codegen::entity::SecondaryMap;
    use cranelift_codegen::ir::ProgramPoint;
    use cranelift_codegen::settings::{self, Configurable};
    use cranelift_module::FuncId;
    use rustc_hash::FxHashSet;
    use std::sync::Arc;

    fn make_isa(pic: bool) -> Arc<dyn cranelift_codegen::isa::TargetIsa> {
        let mut fb = settings::builder();
        fb.set("is_pic", if pic { "true" } else { "false" }).unwrap();
        let flags = settings::Flags::new(fb);
        cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
            .unwrap()
            .finish(flags)
            .unwrap()
    }

    fn with_test_pipe<R>(
        isa: &dyn cranelift_codegen::isa::TargetIsa,
        dbg_slots: &crate::dbglabel::DbgSlots,
        f: impl FnOnce(&mut Pipe<'_>) -> R,
    ) -> R {
        let mut clctx = Context::new();
        let const_tables = FxHashMap::default();
        let region_nn = FxHashMap::default();
        let nowrite = FxHashMap::default();
        let call_frozen = FxHashMap::default();
        let nounwind = FxHashSet::default();
        let scoped = FxHashMap::default();
        let invariant = FxHashSet::default();
        let block_region = FxHashMap::default();
        let prof = FxHashMap::default();
        let region_parent = pliron::cols::ColMap::default();
        let nocap = FxHashMap::default();
        let wclean = FxHashSet::default();
        let mut nonnull = FxHashSet::default();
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
            const_tables: &const_tables,
            region_nn: &region_nn,
            fact_bits: &mut fact_bits,
            clctx: &mut clctx,
            isa,
            fname: "test_fn",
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
            dbg_slots,
            target: crate::target::of_isa(isa),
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
        f(&mut p)
    }

    /// Two functions whose debug ids differ by an order-preserving
    /// relabelling encode alike, and decoding gives each its own back.
    #[test]
    fn lab_rank_encodes_relabelled_functions_alike() {
        use cranelift_codegen::ir::{
            InstBuilder, StackSlotData, StackSlotKey, StackSlotKind, ValueLabelAssignments, types,
        };
        let mk = |g: &dyn Fn(u32) -> u32| {
            let mut f = Function::new();
            let b = f.dfg.make_block();
            f.layout.append_block(b);
            let ss = f.create_sized_stack_slot(StackSlotData::new_with_key(
                StackSlotKind::ExplicitSlot,
                8,
                0,
                StackSlotKey::new(g(4) as u64),
            ));
            use cranelift_codegen::cursor::Cursor;
            let mut c = cranelift_codegen::cursor::FuncCursor::new(&mut f).at_bottom(b);
            let v = c.ins().iconst(types::I32, 1);
            let w = c.ins().iadd(v, v);
            c.ins().stack_store(types::I32, w, ss, 0);
            c.ins().return_(&[]);
            crate::dbglabel::add(&mut f.dfg, &[(v, g(9)), (w, g(2)), (w, g(9))]);
            let mut ds = crate::dbglabel::DbgSlots::default();
            ds.insert((g(4) as u64, 0, 4), vec![g(12)]);
            (f, ds)
        };
        let id = |x: u32| x;
        let re = |x: u32| 5 * x + 3;
        let (fa, da) = mk(&id);
        let (fb, db) = mk(&re);
        let (LabTable::Rank(ra), LabTable::Rank(rb)) = (lab_table_with(&fa, &da, true), lab_table_with(&fb, &db, true))
        else {
            panic!("no rank table")
        };
        let (mut ea, mut eb) = (fa.stencil.clone(), fb.stencil.clone());
        ra.map(&mut ea, true).unwrap();
        rb.map(&mut eb, true).unwrap();
        assert_eq!(ea.dfg.values_labels, eb.dfg.values_labels);
        assert_eq!(ea.sized_stack_slots.values().next().unwrap().key, eb.sized_stack_slots.values().next().unwrap().key);
        let (sa, sb) = (ra.slots(&da).unwrap(), rb.slots(&db).unwrap());
        assert_eq!(sa, sb);
        // A hit replays `fa`'s entry into `fb`: decoded through `fb`'s table.
        rb.map(&mut ea, false).unwrap();
        assert_eq!(ea.dfg.values_labels, fb.stencil.dfg.values_labels);
        let labs = |f: &FunctionStencil| -> Vec<u32> {
            f.dfg.values_labels.iter().flat_map(|vl| vl.values()).flat_map(|a| match a {
                ValueLabelAssignments::Starts(s) => s.iter().map(|x| x.label.as_u32()).collect(),
                _ => vec![],
            }).collect()
        };
        assert!(labs(&ea).contains(&re(9)) && !labs(&ea).contains(&9));
        // A label the table does not hold is refused, not guessed.
        let mut odd = fa.stencil.clone();
        crate::dbglabel::add(&mut odd.dfg, &[(Value::from_u32(0), 77)]);
        assert!(ra.map(&mut odd, true).is_none());
    }

    #[test]
    fn fn_inputs_tracks_dbg_slots_and_isa_flags() {
        let isa0 = make_isa(false);
        let isa1 = make_isa(true);
        let empty = crate::dbglabel::DbgSlots::default();
        let k0 = with_test_pipe(isa0.as_ref(), &empty, |p| {
            let mut an = Analysis::default();
            fn_inputs(p, &mut an)
        });
        let k_isa = with_test_pipe(isa1.as_ref(), &empty, |p| {
            let mut an = Analysis::default();
            fn_inputs(p, &mut an)
        });
        assert_ne!(k0, k_isa, "fn_inputs must distinguish ISA flag changes");

        let mut dbg = crate::dbglabel::DbgSlots::default();
        dbg.insert((7, 0, 8), vec![1, 2]);
        let k_dbg = with_test_pipe(isa0.as_ref(), &dbg, |p| {
            let mut an = Analysis::default();
            fn_inputs(p, &mut an)
        });
        assert_ne!(k0, k_dbg, "fn_inputs must distinguish dbg_slots changes");
    }

    #[test]
    fn step_state_hash_tracks_intra_pipeline_mutations() {
        let isa = make_isa(false);
        let empty = crate::dbglabel::DbgSlots::default();
        let base = with_test_pipe(isa.as_ref(), &empty, |p| step_state_hash(p));
        let h_sm = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.slots_merged = true;
            step_state_hash(p)
        });
        let h_reap = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.since_reap = true;
            step_state_hash(p)
        });
        let h_sf = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.site_facts.add_nonnull(
                Value::from_u32(1),
                ProgramPoint::Block(cranelift_codegen::ir::Block::from_u32(0)),
            );
            step_state_hash(p)
        });
        let h_ek = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.edge_kills.push((
                cranelift_codegen::ir::StackSlot::from_u32(0),
                cranelift_codegen::ir::Inst::from_u32(0),
                1,
            ));
            step_state_hash(p)
        });
        let h_lt = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.lifetimes.push((
                vec![cranelift_codegen::ir::StackSlot::from_u32(0)],
                None,
                cranelift_codegen::ir::Block::from_u32(0),
                true,
            ));
            step_state_hash(p)
        });
        assert_ne!(base, h_sm, "step_state_hash must track slots_merged");
        assert_ne!(base, h_reap, "step_state_hash must track since_reap");
        assert_ne!(base, h_sf, "step_state_hash must track site_facts");
        assert_ne!(base, h_ek, "step_state_hash must track edge_kills");
        assert_ne!(base, h_lt, "step_state_hash must track lifetimes");
    }

    #[test]
    fn store_writes_and_roundtrips_without_leaving_tmp() {
        let dir = std::env::temp_dir().join(format!("pliron-sc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("entry.bin");
        store(&path, &vec![1u32, 2, 3]);
        assert_eq!(load::<u32>(&path), vec![1u32, 2, 3]);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        assert_eq!(entries.len(), 1, "no stale .tmp files may remain: {entries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uen_data_only_function_rebinds_ns1_and_refuses_verbatim() {
        let isa = make_isa(false);
        let empty = crate::dbglabel::DbgSlots::default();

        // Producer: data-only function referencing ns1:76 (empty uen_syms!).
        let mut prod_params = FunctionParameters::new();
        let uref = prod_params.ensure_user_func_name(UserExternalName {
            namespace: 1,
            index: 76,
        });
        let names = with_test_pipe(isa.as_ref(), &empty, |p| uen_names(p, &prod_params));
        assert_eq!(
            names,
            Some(vec![None]),
            "data-only function with empty uen_syms must emit positional ns1 entry, not verbatim []"
        );

        // Consumer: same logical data-only function, but module-local DataId is ns1:12.
        let names = names.unwrap();
        let remaps = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.clctx.func.params.ensure_user_func_name(UserExternalName {
                namespace: 1,
                index: 12,
            });
            uen_remaps(p, &prod_params, &names)
        });
        assert_eq!(
            remaps,
            Some(vec![(
                uref,
                UserExternalName {
                    namespace: 1,
                    index: 12,
                },
            )]),
            "consumer must rebind producer ns1:76 to its own ns1:12"
        );

        // Legacy verbatim entry (names = []) with non-empty ns1 MUST be refused.
        let legacy = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.clctx.func.params.ensure_user_func_name(UserExternalName {
                namespace: 1,
                index: 12,
            });
            uen_remaps(p, &prod_params, &[])
        });
        assert_eq!(
            legacy, None,
            "verbatim names=[] must be refused whenever params holds ns1 entries"
        );

        // Exact namespace equality: ns2 consumer must not rebind producer ns1.
        let ns_mismatch = with_test_pipe(isa.as_ref(), &empty, |p| {
            p.clctx.func.params.ensure_user_func_name(UserExternalName {
                namespace: 2,
                index: 12,
            });
            uen_remaps(p, &prod_params, &names)
        });
        assert_eq!(
            ns_mismatch, None,
            "cross-namespace non-zero rebind (ns1 vs ns2) must be refused"
        );

        // Unresolvable ns0 with empty uen_syms must refuse publication.
        let mut fn_params = FunctionParameters::new();
        fn_params.ensure_user_func_name(UserExternalName {
            namespace: 0,
            index: 3,
        });
        let fn_names = with_test_pipe(isa.as_ref(), &empty, |p| uen_names(p, &fn_params));
        assert_eq!(
            fn_names, None,
            "unresolved namespace-0 function with empty uen_syms must not publish verbatim"
        );
    }

    #[test]
    fn r10_stepcache_keys_cover_vfacts_flags_and_mutable_tables() {
        use cranelift_codegen::ir::Opcode;
        let isa = make_isa(false);
        let empty = FxHashMap::default();
        let key_with = |f: &dyn Fn(&mut Pipe)| -> [u8; 32] {
            with_test_pipe(isa.as_ref(), &empty, |p| {
                f(p);
                let mut an = Analysis::default();
                fn_inputs(p, &mut an)
            })
        };
        let step_with = |f: &dyn Fn(&mut Pipe)| -> [u8; 32] {
            with_test_pipe(isa.as_ref(), &empty, |p| {
                f(p);
                step_state_hash(p)
            })
        };
        let v0 = Value::from_u32(0);
        let v1 = Value::from_u32(1);
        let v2 = Value::from_u32(2);
        let v3 = Value::from_u32(3);
        let v4 = Value::from_u32(4);

        // Bug #2: vfacts.nw.{op, args} must distinguish keys.
        let nw_add = key_with(&|p| {
            p.vfacts.nw.insert(
                v2,
                crate::vfacts::Nw {
                    bits: crate::vfacts::NUW,
                    op: Opcode::Iadd,
                    args: [v0, v1],
                },
            );
        });
        let nw_sub = key_with(&|p| {
            p.vfacts.nw.insert(
                v2,
                crate::vfacts::Nw {
                    bits: crate::vfacts::NUW,
                    op: Opcode::Isub,
                    args: [v0, v1],
                },
            );
        });
        let nw_arg = key_with(&|p| {
            p.vfacts.nw.insert(
                v2,
                crate::vfacts::Nw {
                    bits: crate::vfacts::NUW,
                    op: Opcode::Iadd,
                    args: [v0, v3],
                },
            );
        });
        assert_ne!(nw_add, nw_sub, "vfacts.nw.op must affect fn_inputs");
        assert_ne!(nw_add, nw_arg, "vfacts.nw.args must affect fn_inputs");

        // Bug #3: vfacts.gep_nuw.{args, scaled_off.0} must distinguish keys.
        let gn_a = key_with(&|p| {
            p.vfacts.gep_nuw.insert(
                v2,
                crate::vfacts::GepNuw {
                    args: [v0, v1],
                    const_off: None,
                    scaled_off: Some((v3, 2)),
                },
            );
        });
        let gn_idx = key_with(&|p| {
            p.vfacts.gep_nuw.insert(
                v2,
                crate::vfacts::GepNuw {
                    args: [v0, v1],
                    const_off: None,
                    scaled_off: Some((v4, 2)),
                },
            );
        });
        let gn_arg = key_with(&|p| {
            p.vfacts.gep_nuw.insert(
                v2,
                crate::vfacts::GepNuw {
                    args: [v0, v4],
                    const_off: None,
                    scaled_off: Some((v3, 2)),
                },
            );
        });
        assert_ne!(gn_a, gn_idx, "vfacts.gep_nuw.scaled_off.0 must affect fn_inputs");
        assert_ne!(gn_a, gn_arg, "vfacts.gep_nuw.args must affect fn_inputs");

        // Bug #4 & #9: flags_key (incl. keep_dbg_slots) must affect fn_inputs.
        let mut f_dbg = crate::pipeline::FnFlags::default();
        f_dbg.keep_dbg_slots = true;
        let k_plain = crate::pipeline::flags_key(&crate::pipeline::FnFlags::default());
        let k_dbg = crate::pipeline::flags_key(&f_dbg);
        assert_ne!(k_plain, k_dbg, "flags_key must include keep_dbg_slots");

        // Bug #5: step_state_hash must cover nonnull and vfacts mutations.
        let sh0 = step_with(&|_| {});
        let sh_nn = step_with(&|p| {
            p.nonnull.insert(v0);
        });
        let sh_vf = step_with(&|p| {
            p.vfacts.range.insert(v0, (8, 0, 1));
        });
        assert_ne!(sh0, sh_nn, "step_state_hash must cover p.nonnull");
        assert_ne!(sh0, sh_vf, "step_state_hash must cover p.vfacts.range");
    }
}
