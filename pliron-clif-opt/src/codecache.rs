//! The compile tier of the step cache (`PLIRON_CODECACHE=1`, opt-in):
//! Cranelift's `Context::compile` of a function's final CLIF, cached on
//! disk next to the pipe and step trees (`$PLIRON_CACHE_DIR/code/`).
//!
//! The pipe tier replays a function's optimized CLIF; until this tier the
//! machine code was then compiled again on every build (16.8G of a warm
//! ripgrep rebuild, `docs/history/2026-12-25-rg-smallfn-attrib.md`).
//!
//! **What a hit means.** An entry is the `CompiledCode` a real compile
//! produced (bytes, relocations, traps, call sites, unwind and frame
//! information, source locations, value-label ranges), plus what the
//! embedder reads off the compile besides it: the FASTCC written-register
//! set and the debug slot variables. It is replayed when every input of
//! that compile is equal, so a hit is byte-identical by construction. The
//! key ([`key`]) covers:
//!
//! - the code itself: `PLIRON_BUILD_ID` (pliron-clif-opt's whole source
//!   graph with the vendored Cranelift) and the embedder's own build id
//!   (`extra`: pliron-clif-lower's source and vendored regalloc2, which the
//!   step tier does not need and does not hash);
//! - the function as handed to `compile`: its full stencil (serialized,
//!   as `stepcache::stencil_hash`), its name, its `base_srcloc` (final
//!   source locations are absolute) and its external names *by raw
//!   `(namespace, index)`*: an entry never crosses a numbering, which
//!   costs sharing between modules and nothing on a rebuild;
//! - the ISA: name, triple, shared flags and ISA flags (target features);
//! - the environment: every `PLIRON_*` variable but the cache's own
//!   configuration and pure reporting ([`IGNORED`]), with its value. The
//!   vendored Cranelift and regalloc2 read their knobs with
//!   `std::env::var`, not through recorded reads, so the tier takes all
//!   of them instead of a read set: any knob change misses;
//! - thread state the embedder sets around the compile (`extra`): the
//!   vector move width, the FASTCC callee table and whether FASTCC records,
//!   the wasm division modes, disassembly and debug-info requests.
//!
//! **Bypass.** The tier is off for a process that asks for reports a
//! compile prints or checks a compile runs ([`bypassed`]): tracing,
//! remarks, the verifier and checkers, and any `PLIRON_*` variable named
//! like a report (`_DEBUG`, `_TRACE`, `_STATS`, ...). A replayed compile
//! prints nothing, and a check that did not run must not read as a pass.
//! Also off under `PLIRON_OPT_BISECT` (as the other tiers) and with a
//! `PLIRON_*` value naming a file (`@path`), whose content the key would
//! not see.
//!
//! **Disk format.** One file per key, `code/<xx>/<key>.bin`, a postcard
//! [`Entry`]. No stability guarantee across builds: the build ids are in
//! the key, so a rebuilt backend never reads an older entry (it misses and
//! the entry ages out). A file that fails to decode is a miss. Writes go
//! through a temporary file and a rename, so a reader never sees half an
//! entry; concurrent writers of one key write equal bytes. Eviction is the
//! step cache's (`PLIRON_STEPCACHE_MB`, LRU by mtime over all three
//! trees); a hit touches its file.
//!
//! **What is not cached.** A failed compile (it is an error or a panic
//! either way), a compile that changed the function's external-name table
//! (emission resolves relocations through the post-compile table, and a
//! hit keeps the pre-compile one: the store refuses), wasm (no Cranelift
//! compile).
//!
//! `PLIRON_CODECACHE_CHECK=1` (observability) compiles on a hit anyway and
//! panics if the stored entry differs from the fresh one: the tier's
//! correctness oracle.

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::{CompiledCode, PlironRegSet};
use serde::{Deserialize, Serialize};
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::stepcache::{Sha, file_path, stencil_hash, touch};

/// What one compile produced. `PartialEq` for the check mode.
#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub struct Entry {
    pub code: CompiledCode,
    /// The FASTCC written-register set (`pliron_fastcc_written_peek` right
    /// after the compile); `None` outside FASTCC or without a set.
    pub written: Option<PlironRegSet>,
    /// The function's debug slot variables, computed from the post-compile
    /// function (`None` in a build without debug info).
    pub dbg_vars: Option<Vec<(u32, i64)>>,
}

/// `PLIRON_*` variables left out of the key: the caches' own
/// configuration and reporting that gates no transform and prints nothing
/// from inside a compile.
pub const IGNORED: &[&str] = &[
    "PLIRON_CODECACHE",
    "PLIRON_CODECACHE_CHECK",
    "PLIRON_CODECACHE_MIN",
    "PLIRON_CGUCACHE",
    "PLIRON_CGUCACHE_CHECK",
    "PLIRON_STEPCACHE",
    "PLIRON_STEPCACHE_MB",
    "PLIRON_PIPECACHE",
    "PLIRON_PIPECACHE_SLRANK",
    "PLIRON_PIPECACHE_LABRANK",
    "PLIRON_STEPENTRIES",
    "PLIRON_CACHE_DIR",
    "PLIRON_CACHE_LOG",
    "PLIRON_CACHE_NOHIT",
    "PLIRON_CACHE_KEYDBG",
    "PLIRON_CACHE_DBGFN",
    "PLIRON_MEMCACHE",
    "PLIRON_MEMCACHE_MB",
    "PLIRON_MCPROF",
    "PLIRON_MCLOGFN",
    "PLIRON_TRACE_FILE",
    "PLIRON_TIMING",
    "PLIRON_TIMING_CPU",
    "PLIRON_MEM_MARK",
    "PLIRON_VERSION",
    "PLIRON_BACKEND",
    "PLIRON_WASM_LD",
    "PLIRON_PROFILE",
    "PLIRON_CRATES_NOCACHE",
];

/// Variables whose presence turns the tier off: a compile prints for them
/// or checks itself.
const BYPASS: &[&str] = &[
    "PLIRON_TRACE",
    "PLIRON_REMARKS",
    "PLIRON_RA_EXPLAIN",
    "PLIRON_RA_CHECK",
    "PLIRON_VERIFY",
    "PLIRON_DIFFCHECK",
    "PLIRON_LAYOUT_STATS",
    "PLIRON_FRAME_INFO",
    "PLIRON_PRECOMPILE",
    "PLIRON_PREVCODE",
    "PLIRON_EH_FN",
    "PLIRON_EH_LOCAL",
    "PLIRON_FLAGDUP_FN",
    "PLIRON_CLIF",
    "PLIRON_DUMP",
    "PLIRON_DUMP_OPT",
];

/// Name suffixes of reporting knobs (`PLIRON_EXITPOST_DEBUG`,
/// `PLIRON_RA2_POSTOPT_STATS`, `PLIRON_EH_TRACE`, ...): also a bypass.
const BYPASS_SUFFIX: &[&str] =
    &["_DEBUG", "_DBG", "_STATS", "_TRACE", "_EXPLAIN", "_CHECK", "_LOG", "_DUMP", "_INFO"];

struct Env {
    /// `K=V;` for every keyed variable, sorted.
    fp: String,
    bypass: bool,
    /// `PLIRON_TRACE` names only `pliron::cgucache` (the CGU tier's own
    /// decisions): neither keyed nor a bypass.
    trace_cgu: bool,
}

fn env() -> &'static Env {
    static E: std::sync::LazyLock<Env> = std::sync::LazyLock::new(|| {
        let mut kv: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())))
            .filter(|(k, _)| k.starts_with("PLIRON_"))
            .collect();
        kv.sort();
        let mut bypass = false;
        let mut trace_cgu = false;
        let mut fp = String::new();
        for (k, v) in &kv {
            if IGNORED.contains(&k.as_str()) {
                continue;
            }
            if k == "PLIRON_TRACE" && v.split(',').all(|d| d.trim().starts_with("pliron::cgucache")) {
                trace_cgu = true;
                continue;
            }
            if BYPASS.contains(&k.as_str())
                || BYPASS_SUFFIX.iter().any(|s| k.ends_with(s))
                || v.starts_with('@')
            {
                bypass = true;
            }
            fp.push_str(k);
            fp.push('=');
            fp.push_str(v);
            fp.push(';');
        }
        Env { fp, bypass, trace_cgu }
    });
    &E
}

/// Whether this process reports or checks what a compile does (see the
/// module comment): the tier stays off.
pub fn bypassed() -> bool {
    let e = env();
    e.bypass || (pliron_cfg::tracing_on() && !e.trace_cgu) || pliron_cfg::remarks_on()
}

/// The tier is on: `PLIRON_CODECACHE=1`, the step cache's disk tier on
/// (it owns the directory and its eviction), no bisection, no bypass.
pub fn on() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        crate::config::env_is("PLIRON_CODECACHE", "1")
            && crate::stepcache::enabled()
            && !crate::stepcache::bisecting()
            && !bypassed()
    });
    *ON
}

/// Whether `func` is large enough to go through the tier: at least
/// `PLIRON_CODECACHE_MIN` instructions in its layout (default 16,
/// `DEFAULT_VALUES`). A lookup and a store
/// are a file each; for a small function they cost more than its compile.
/// Which functions take part changes no output.
pub fn worth(func: &cranelift_codegen::ir::Function) -> bool {
    static MIN: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        crate::config::env_get("PLIRON_CODECACHE_MIN")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    let min = *MIN;
    let mut n = 0usize;
    for b in func.layout.blocks() {
        n += func.layout.block_insts(b).count();
        if n >= min {
            return true;
        }
    }
    n >= min
}

/// Correctness oracle: compile on a hit too and compare.
pub fn check() -> bool {
    static C: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::config::env_is("PLIRON_CODECACHE_CHECK", "1"));
    *C
}

pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static MISSES: AtomicU64 = AtomicU64::new(0);
pub static STORES: AtomicU64 = AtomicU64::new(0);
pub static REFUSED: AtomicU64 = AtomicU64::new(0);

/// The key of compiling `func` for `isa` (see the module comment); `extra`
/// is the embedder's build id and thread state, already serialized.
pub fn key(func: &Function, isa: &dyn TargetIsa, extra: &[u8]) -> [u8; 32] {
    let mut h = Sha::new();
    b"plcc1".hash(&mut h);
    env!("PLIRON_BUILD_ID").hash(&mut h);
    extra.hash(&mut h);
    isa.name().hash(&mut h);
    isa.triple().to_string().hash(&mut h);
    isa.flags().hash(&mut h);
    isa.isa_flags_hash_key().hash(&mut h);
    env().fp.hash(&mut h);
    func.name.to_string().hash(&mut h);
    params_hash_into(&mut h, func);
    stencil_hash(&mut h, &func.stencil);
    h.finish32()
}

fn params_hash_into(h: &mut Sha, func: &Function) {
    let params = &func.params;
    params.base_srcloc().hash(h);
    let names = params.user_named_funcs();
    (names.len() as u64).hash(h);
    for n in names.values() {
        (n.namespace, n.index).hash(h);
    }
}

/// Hash of the function's external-name table and base source location:
/// the store compares it before and after the compile.
pub fn params_hash(func: &Function) -> [u8; 32] {
    let mut h = Sha::new();
    params_hash_into(&mut h, func);
    h.finish32()
}

/// The FASTCC callee table installed for a compile, for its key: sorted,
/// serialized.
pub fn fcc_bytes(callees: &[((u32, u32), PlironRegSet)]) -> Vec<u8> {
    let mut t: Vec<_> = callees.to_vec();
    t.sort_by_key(|e| e.0);
    postcard::to_allocvec(&t).unwrap_or_else(|_| vec![0xff])
}

/// The entry stored under `k`, if any decodes.
pub fn get(k: &[u8; 32]) -> Option<Entry> {
    let got = blob_get("code", k).and_then(|b| postcard::from_bytes::<Entry>(&b).ok());
    match &got {
        Some(_) => HITS.fetch_add(1, Relaxed),
        None => MISSES.fetch_add(1, Relaxed),
    };
    got
}

/// Store `e` under `k`. Failures are silent (a later miss).
pub fn put(k: &[u8; 32], e: &Entry) {
    let Ok(blob) = postcard::to_allocvec(e) else { return };
    if blob_put("code", k, &blob) {
        STORES.fetch_add(1, Relaxed);
    }
}

/// The file stored under `k` in the cache tree `kind` (`code`, `cgu`),
/// touched for the LRU on a read.
pub fn blob_get(kind: &str, k: &[u8; 32]) -> Option<Vec<u8>> {
    let path = file_path(kind, k)?;
    let b = std::fs::read(&path).ok()?;
    touch(&path);
    Some(b)
}

/// Store `blob` under `k` in the tree `kind`: written to a temporary and
/// renamed, so a reader sees a whole file or none. False on failure (a
/// later miss).
pub fn blob_put(kind: &str, k: &[u8; 32], blob: &[u8]) -> bool {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(path) = file_path(kind, k) else { return false };
    let Some(parent) = path.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let seq = TMP_SEQ.fetch_add(1, Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("entry");
    let tmp = parent.join(format!("{name}.{}.{seq}.tmp", std::process::id()));
    let ok = std::fs::write(&tmp, blob).is_ok() && std::fs::rename(&tmp, &path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    crate::stepcache::evict_scan();
    ok
}

/// The keyed environment: every `PLIRON_*` variable but [`IGNORED`], as
/// sorted `K=V;` pairs.
pub fn env_fingerprint() -> &'static str {
    &env().fp
}

/// One line of counters (`PLIRON_MCPROF=1`).
pub fn stats_line() -> String {
    format!(
        "codecache hits={} misses={} stores={} refused={}",
        HITS.load(Relaxed),
        MISSES.load(Relaxed),
        STORES.load(Relaxed),
        REFUSED.load(Relaxed)
    )
}
