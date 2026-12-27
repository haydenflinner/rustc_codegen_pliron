//! The CGU tier of the step cache (`PLIRON_CGUCACHE`, default on, `=0`
//! off): a whole codegen unit's IR passes, lowering, CLIF pipeline and
//! compile replayed from `$PLIRON_CACHE_DIR/cgu/` when the unit and
//! everything it reads are what they were. Design: `docs/history/2026-12-25-rebuild-front.md` §4.
//!
//! **Two stages, two keys.** A participant CGU (the xfacts merge) runs
//! stage A (finish_pre, `iropt_head`, publish its facts), waits for the
//! ordinals it adopts from, then stage B (adopt, `iropt_tail`, lowering,
//! object). So:
//!
//! - **Key A** ([`key_a`]) covers the CGU as the pool receives it: the
//!   pliron module and the `State` side tables the frontend filled (through
//!   `lto_ir::encode_module_key`, the complete IR serializer fat LTO
//!   round-trips through, plus [`residue`] for every `State` field it does
//!   not encode), `CrateCfg`, the stage mode, the CGU's name where it reaches
//!   the object (ELF and COFF file symbols, not Mach-O), the whole `PLIRON_*`
//!   fingerprint ([`pliron_clif_opt::codecache::env_fingerprint`]) and the
//!   backend dylib's bytes. Entry A is the facts stage A published and the
//!   `(symbol, type)` keys stage B's adopt will look up.
//! - **Key B** = key A plus [`State::adopt_digest`]: the merged facts adopt
//!   reads for those keys (all it reads from outside the CGU). Entry B is
//!   the CGU's output (`Finished`).
//!
//! A non-participant (`Whole`) job has one key, A with a different mode
//! byte, and stores entry B under it.
//!
//! **On a build.** Entry A found: its facts are published at once (no IR
//! pass runs), the job parks on the stored keys' owners as usual, and at
//! stage B entry B is looked up. Found: the object, nothing else runs. Not
//! found (only a foreign fact changed): stage A's work runs after all, its
//! facts are compared with the stored ones (a difference is a key gap and
//! a hard error: others may already have adopted them), and B runs.
//!
//! **What is not keyed, and why that is sound.** Every `State` field is
//! named in [`residue`] by an exhaustive destructure (a new field does not
//! compile until it is classified). A field the encoder does not cover and
//! that holds `Ptr`/`Value` keys must be empty at key time, or the CGU is
//! not cached (`miss reason`). Process-wide state a CGU reads during its
//! passes: `GLOBAL_FACTS` (key B), the step, code and memory caches (speed
//! only, outputs identical), PGO and devirt data (bypassed).
//!
//! **Bypassed**: `--emit llvm-ir`, PGO, devirt, fat LTO or an LTO payload,
//! wasm, `-g` (the key encoder declines debug info), `PLIRON_XFACTS_ALL`,
//! the serial whole-crate path (`PLIRON_CGUPAR=0`, `PLIRON_OPT_BISECT`; the
//! serial chunks of `PLIRON_CHUNK` take part), and every
//! knob [`pliron_clif_opt::codecache::bypassed`] names, plus knobs that
//! write report files or time and trace the compile (`PLIRON_TRACE_FILE`,
//! `PLIRON_TIMING`, `PLIRON_MEM_MARK`, `*_PROF`, ...: [`BYPASS`]).
//!
//! **Disk format**: `cgu/<xx>/<key>.bin`, one file per entry (a tag byte,
//! then the payload), written as tmp + rename, LRU-evicted with the other
//! trees. Valid only for the backend build that wrote it (its bytes are in
//! the key).
//!
//! **The oracle**: `PLIRON_CGUCACHE_CHECK=1` runs every CGU in full; where
//! an entry exists it must equal the fresh result (facts and outputs), or
//! the compile panics. Stanza `cgucache`; `harness/editsweep.py` checks
//! warm rebuilds after source edits against cold builds.

use std::hash::{Hash, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use pliron::context::{Context, Ptr};
use pliron::operation::Operation;
use pliron_clif_opt::codecache;
use pliron_clif_opt::stepcache::Sha;
use pliron_ir_opt::state::State;

use crate::cgupool::{CrateCfg, Finished};

/// Bump when an entry's layout or the key's composition changes.
const VERSION: &[u8] = b"plcgu2";

/// Knobs that make a compile write a report file, or print or time what it
/// does, as it goes: a replay would skip the write or report nothing. The
/// compile tier keys past some of them (`codecache::IGNORED`: it replays
/// one function and the rest of the compile still reports); a CGU replay
/// leaves nothing of the CGU's work to report on.
const BYPASS: &[&str] = &[
    "PLIRON_CORPUS",
    "PLIRON_XCGU_OUTCOME",
    "PLIRON_INLINE_SIZELOG",
    "PLIRON_OPT_FNS_LOG",
    "PLIRON_STEP_FNS_LOG",
    "PLIRON_PGO",
    "PLIRON_PGO_USE",
    "PLIRON_TRACE_FILE",
    "PLIRON_TIMING",
    "PLIRON_TIMING_CPU",
    "PLIRON_MEM_MARK",
    "PLIRON_MCPROF",
    "PLIRON_MCLOGFN",
    "PLIRON_CACHE_LOG",
    "PLIRON_FNORDER_FILE",
    "PLIRON_MODGEN_FILE",
    "PLIRON_CODEBIN",
    "PLIRON_CGDUMP",
    "PLIRON_CGDUMP2",
    "PLIRON_DUMPFN",
    "PLIRON_DUMPPRE",
    "PLIRON_RA_DUMP_MILLE",
    "PLIRON_ICPROF",
    "PLIRON_EPROF",
    "PLIRON_JT_PROF2",
];

/// Name suffixes of such knobs (`PLIRON_JT_PROF`, `PLIRON_RA_TIME`, any
/// `*_FILE`), on top of `codecache`'s reporting suffixes.
const BYPASS_SUFFIX: &[&str] = &["_PROF", "_TIME", "_FILE"];

pub(crate) static HITS_A: AtomicU64 = AtomicU64::new(0);
pub(crate) static HITS_B: AtomicU64 = AtomicU64::new(0);
pub(crate) static MISSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static BYPASSED: AtomicU64 = AtomicU64::new(0);
/// Entries the oracle compared with a fresh run (both stages).
pub(crate) static CHECKED: AtomicU64 = AtomicU64::new(0);
/// Outputs not stored because their adopt read other facts than key B's
/// digest (`cgupool::cc_finish`); always 0 in a correct schedule.
pub(crate) static RACES: AtomicU64 = AtomicU64::new(0);

/// The tier is on for this process.
pub(crate) fn on() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        pliron_cfg::env_is("PLIRON_CGUCACHE", "1")
            && pliron_clif_opt::stepcache::enabled()
            && !pliron_clif_opt::stepcache::bisecting()
            && !codecache::bypassed()
            && !BYPASS.iter().any(|k| std::env::var_os(k).is_some())
            && !std::env::vars_os().any(|(k, _)| {
                k.to_str().is_some_and(|k| k.starts_with("PLIRON_") && BYPASS_SUFFIX.iter().any(|s| k.ends_with(s)))
            })
    });
    *ON
}

/// Allow the CGU tier on non-fat-LTO units that carry an embedded LTO IR
/// payload (default `rlib` builds with `-Cembed-bitcode=yes`).
/// Opt-in: `PLIRON_CGUCACHE_RLIB=1`.
fn rlib_on() -> bool {
    pliron_cfg::env_is("PLIRON_CGUCACHE_RLIB", "1")
}

/// The oracle (`PLIRON_CGUCACHE_CHECK=1`): run everything, compare.
pub(crate) fn check() -> bool {
    static C: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_CGUCACHE_CHECK", "1"));
    *C
}

static BACKEND: OnceLock<Option<[u8; 32]>> = OnceLock::new();

/// Record the backend's identity: the bytes of the dylib
/// `-Zcodegen-backend` names (every crate it is built from, vendored or
/// not). Called once per crate, on the main thread. Unknown (a backend
/// named, not given by path): the tier stays off.
pub(crate) fn init(sess: &rustc_session::Session) {
    if !on() {
        return;
    }
    BACKEND.get_or_init(|| {
        let p = sess.opts.unstable_opts.codegen_backend.as_deref()?;
        let bytes = std::fs::read(p).ok()?;
        let mut h = Sha::new();
        h.write(&bytes);
        Some(h.finish32())
    });
}

/// Which CGU path a key is for: the staged participant path or a `Whole`
/// job (different passes run, different facts handling).
#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Staged,
    Whole,
}

/// Key A and, when already encoded in the LTO payload format for a non-fat-LTO
/// rlib, the encoded IR bytes so `finish_pre_with` avoids encoding twice.
pub(crate) struct KeyA {
    pub hash: [u8; 32],
    pub lto_ir: Option<Vec<u8>>,
}

/// Key A of a CGU, or why it is not cached. Call after
/// `replicate_share`, before `finish_pre`.
pub(crate) fn key_a(
    ctx: &Context,
    st: &State,
    module: Ptr<Operation>,
    name: &str,
    cfg: &CrateCfg,
    mode: Mode,
) -> Result<KeyA, &'static str> {
    if !on() {
        return Err("off");
    }
    if cfg.emit_ir {
        return Err("emit-ir");
    }
    if cfg.icp.is_some() {
        return Err("devirt");
    }
    if cfg.fat_lto || (st.lto_payload.is_some() && !rlib_on()) {
        return Err("lto");
    }
    if cfg.target.is_wasm() || cfg.isa.is_none() {
        return Err("wasm");
    }
    let Some(Some(backend)) = BACKEND.get() else {
        return Err("backend");
    };
    let mut h = Sha::new();
    VERSION.hash(&mut h);
    backend.hash(&mut h);
    codecache::env_fingerprint().hash(&mut h);
    // The CGU's name reaches the object only as an ELF/COFF file symbol
    // (cranelift-object's `add_file_symbol`; the Mach-O writer has none),
    // and rustc numbers CGUs by size, so an edit renames others. Mach-O
    // keys leave it out.
    let noir = pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_CGUCACHE_NOIR");
    let name_keyed = noir || !matches!(cfg.fmt, pliron_ir_opt::pgo::ObjFmt::MachO);
    if name_keyed {
        name.hash(&mut h);
    }
    (mode as u8).hash(&mut h);
    cfg_hash(cfg, &mut h);
    // Bisection probe, a miscompile: key A without the IR and the State
    // tables, so an edited CGU replays its old output (the `cgucache`
    // stanza proves it notices).
    // (It keeps the name, or every CGU would share one key.)
    let mut sink = Sha::new();
    residue(st, if noir { &mut sink } else { &mut h }, name_keyed)?;
    let reuse_lto = rlib_on()
        && !cfg.fat_lto
        && st.lto_payload.is_some()
        && !noir
        && st.dbg.is_none()
        && st.asm.is_empty()
        && st.aliases.is_empty()
        && st.wasm_imports.is_empty()
        && pliron_cfg::pass_enabled("PLIRON_LTO_IR");
    let bytes = if reuse_lto {
        crate::lto_ir::encode_module(ctx, st, module).ok_or("encode")?
    } else {
        crate::lto_ir::encode_module_key(ctx, st, module).ok_or("encode")?
    };
    if !noir {
        bytes.hash(&mut h);
    }
    // `PLIRON_CGUCACHE_PARTS=1` (reporting; keyed like any knob, so set it
    // on both builds): each part of key A on its own, to see which input
    // an edit reached.
    if pliron_cfg::env_is("PLIRON_CGUCACHE_PARTS", "1") {
        let part = |f: &dyn Fn(&mut Sha)| {
            let mut p = Sha::new();
            f(&mut p);
            let d = p.finish32();
            format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
        };
        let r = part(&|p| {
            let _ = residue(st, p, name_keyed);
        });
        let c = part(&|p| cfg_hash(cfg, p));
        let i = part(&|p| bytes.hash(p));
        tracing::info!(target: "pliron::cgucache", "cgucache-parts {name} residue={r} cfg={c} ir={i} irlen={}", bytes.len());
    }
    Ok(KeyA {
        hash: h.finish32(),
        lto_ir: reuse_lto.then_some(bytes),
    })
}

/// `PLIRON_CGUCACHE_PARTS=1`: key B's inputs for attribution: the CGU's
/// ordinal, keys A and B, and per adopt query a hash of the merged facts it
/// reads and the ordinals that published it (`harness/cgucache_attr.py`
/// diffs two builds' traces).
pub(crate) fn attr_b(name: &str, ord: u32, a: &[u8; 32], b: &[u8; 32], queries: &[(String, String)], lo: u32) {
    if !pliron_cfg::env_is("PLIRON_CGUCACHE_PARTS", "1") {
        return;
    }
    let hx = |d: &[u8; 32]| format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3]);
    tracing::info!(target: "pliron::cgucache", "cgucache-attrB {name} ord={ord} a={} b={} queries={}", hx(a), hx(b), queries.len());
    for ((sym, ty), (h, from)) in queries.iter().zip(State::adopt_digest_parts(queries, lo, ord)) {
        let from: Vec<String> = from.iter().map(|o| o.to_string()).collect();
        tracing::info!(target: "pliron::cgucache", "cgucache-attrQ {name} {sym} {h:016x} from={} ty={ty}", from.join(","));
    }
}

/// `PLIRON_CGUCACHE_PARTS=1`: a hash of a CGU's output (object and IR
/// text), stored or fresh.
pub(crate) fn attr_out(name: &str, f: &Finished) {
    if !pliron_cfg::env_is("PLIRON_CGUCACHE_PARTS", "1") {
        return;
    }
    let mut h = Sha::new();
    f.obj.hash(&mut h);
    f.ir.hash(&mut h);
    f.asm.hash(&mut h);
    let d = h.finish32();
    tracing::info!(target: "pliron::cgucache", "cgucache-attrOut {name} out={:02x}{:02x}{:02x}{:02x}{:02x}{:02x} objlen={}", d[0], d[1], d[2], d[3], d[4], d[5], f.obj.len());
}

/// Key B: key A and the merged facts stage B's adopt reads.
pub(crate) fn key_b(a: &[u8; 32], digest: &[u8]) -> [u8; 32] {
    let mut h = Sha::new();
    b"B".hash(&mut h);
    a.hash(&mut h);
    // Bisection probe, a miscompile: key B without the adopted facts, so a
    // CGU keeps facts about another CGU's edited function (stanza
    // `cgucache`).
    if !pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_CGUCACHE_NODIGEST") {
        digest.hash(&mut h);
    }
    h.finish32()
}

fn cfg_hash(cfg: &CrateCfg, h: &mut Sha) {
    let CrateCfg {
        optimize,
        xfacts,
        target,
        unwind,
        emit_eh,
        coff_eh,
        emit_ir,
        hot,
        isa,
        wasm_features,
        sse42,
        fmt,
        icp: _,     // bypassed when set (`key_a`)
        fat_lto: _, // bypassed when set
    } = cfg;
    (optimize, xfacts, unwind, emit_eh, coff_eh, emit_ir, hot, sse42).hash(h);
    target.hash(h);
    wasm_features.hash(h);
    format!("{fmt:?}").hash(h);
    if let Some(isa) = isa {
        isa.name().hash(h);
        isa.triple().to_string().hash(h);
        isa.flags().hash(h);
        isa.isa_flags_hash_key().hash(h);
    }
}

/// Every `State` field: hashed, covered by `lto_ir::encode_module`, derived
/// from what is hashed, or required empty (`Err` names it: not cached).
/// The destructure is exhaustive on purpose: a new field must be
/// classified here before the backend builds.
pub(crate) fn residue(st: &State, h: &mut Sha, name_keyed: bool) -> Result<(), &'static str> {
    let State {
        target,
        panic_abort: _, // encoded
        consts: _,      // encoded (every constant an operand or initializer uses)
        const_intern: _, // derived: the interning index of `consts`
        funcs: _,       // encoded (`SerFunc`: every `FuncInfo` field)
        globals: _,     // encoded
        extern_bytes: _, // encoded
        ident_to_sym,
        sym_to_ident: _, // derived: the inverse of `ident_to_sym`
        allocas: _,     // encoded per op
        promoted,
        lt_slices,
        lt_root,
        escape_copies,
        homes,
        sroa_defer,
        sroa_facts,
        sroa_why: _, // reporting only
        calls: _,      // encoded per op
        intrinsics: _, // encoded per op
        rmw: _,        // encoded per op
        strs,
        counter,
        cgu,
        dbg,
        fn_align: _,       // encoded
        eh_personality: _, // encoded
        asm,
        aliases,
        invokes: _, // encoded per op
        fmtfast_sites,
        // The builder's "call just emitted" cursor: the passes only keep it
        // pointing at a call's replacement, nothing reads it after the build.
        last_call: _,
        llvm_stubs,
        volatile: _, // encoded per op
        nonnull: _,  // encoded per op
        ne_null: _,  // encoded per op
        eq_null: _,  // encoded per op
        frozen,
        noalias,
        nowrite,
        willreturn,
        nocapture,
        capsum,
        freenodes,
        writefx,
        nnret,
        fnheat,
        region_frozen,
        region_frozen_op,
        frozen_regions,
        region_nn_op,
        frozen_loads,
        invariant: _, // encoded per op
        region_blocks,
        region_parent,
        inline_hist,
        inline_hist_nodes,
        region_noalias,
        nnargs,
        inbounds: _, // encoded per op
        dead_fns,
        opt_skip,
        lean_discount,
        comb_shape,
        inline_carry,
        inline_hot_copies,
        xcgu_copies,
        xcgu_home,
        xcgu_extra,
        xcgu_made,
        xcrate_body,
        xdedup_cands,
        xdedup_pre_sig,
        xdedup_import_alias,
        xcgu_out,
        xcgufn_kill,
        unopt: _, // encoded
        merge_fns,
        dead_unopt,
        dead_unopt_ops,
        deadunopt_on,
        spec_skip_copies,
        earlydead,
        deadfree,
        lto_payload,
        notrap,
        jumpthread,
        loadfwd,
        slot_dse,
        dse,
        peep,
        tailmerge,
        unreach,
        taildup,
        licm,
        indvars,
        loopidiom,
        loopvec,
        slp,
        bcheck,
        tailrec,
        expect: _, // encoded per op
        wasm_imports,
        prof,
        prof_bcount,
        icall_sites,
        icp_calls,
        icp_inlined,
        icp_aliases,
        prof_as,
        memop_hints,
        prof_hot,
        pgo_inline_suppress,
        prof_edges,
        leaf_memo: _, // a memo of type layouts, recomputed on demand
        facts_adopted: _, // false at key time: set only by the adopt in stage B
    } = st;

    // Debug info: the tables here, what hangs off the IR in the module
    // bytes (`lto_ir::encode_module_key`). Absolute: an edit that moves
    // lines moves every location after it, and the CGUs holding them miss.
    // Bisection probe, a miscompile: `PLIRON_UNSAFE_CGUCACHE_NODBG=1` keys
    // none of it, so a CGU whose lines moved replays its old DWARF (the
    // `cgucache` stanza's leg `g` proves it notices).
    match dbg {
        Some(_) if pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_CGUCACHE_NODBG") => "nodbg".hash(h),
        Some(d) => {
            "dbg".hash(h);
            d.key_hash(h);
        }
        None => "nodbg".hash(h),
    }
    ("asm", asm).hash(h);
    ("aliases", aliases).hash(h);
    let mut wi: Vec<_> = wasm_imports.iter().collect();
    wi.sort_unstable();
    ("wasm_imports", wi).hash(h);
    if let Some(p) = lto_payload {
        if !rlib_on() {
            return Err("lto");
        }
        ("lto_payload", p.as_slice()).hash(h);
    }

    // Scalars and name-keyed tables: hashed.
    target.hash(h);
    if name_keyed {
        cgu.hash(h); // the CGU's name (see `key_a`)
    }
    counter.hash(h);
    (
        *sroa_facts,
        *xcgufn_kill,
        *merge_fns,
        *deadunopt_on,
        *spec_skip_copies,
        *earlydead,
        *deadfree,
        *notrap,
    )
        .hash(h);
    (
        *jumpthread, *loadfwd, *slot_dse, *dse, *peep, *tailmerge, *unreach, *taildup, *licm,
        *indvars, *loopidiom, *loopvec,
    )
        .hash(h);
    (*slp, *bcheck, *tailrec, *pgo_inline_suppress).hash(h);
    prof_hot.hash(h);
    let mut its: Vec<(&String, &String)> = ident_to_sym.iter().collect();
    its.sort_unstable();
    its.hash(h);
    for (tag, set) in [
        ("willreturn", willreturn),
        ("nnret", nnret),
        ("dead_fns", dead_fns),
        ("llvm_stubs", llvm_stubs),
        ("xcgu_copies", xcgu_copies),
        ("xcgu_home", xcgu_home),
        ("xcgu_extra", xcgu_extra),
        ("xcgu_made", xcgu_made),
        ("xcrate_body", xcrate_body),
        ("dead_unopt", dead_unopt),
    ] {
        tag.hash(h);
        let mut v: Vec<&String> = set.iter().collect();
        v.sort_unstable();
        v.hash(h);
    }
    let mut xdc: Vec<(&String, Option<&str>)> = xdedup_cands
        .iter()
        .map(|(k, v)| (k, v.as_deref()))
        .collect();
    xdc.sort_unstable();
    ("xdedup_cands", xdc).hash(h);
    let mut v: Vec<(&String, &bool)> = nowrite.iter().collect();
    v.sort_unstable();
    v.hash(h);
    let mut v: Vec<(&String, &u64)> = writefx.iter().collect();
    v.sort_unstable();
    v.hash(h);
    for m in [nocapture, freenodes] {
        let mut v: Vec<(&String, Vec<u32>)> = m
            .iter()
            .map(|(k, s)| {
                let mut e: Vec<u32> = s.iter().copied().collect();
                e.sort_unstable();
                (k, e)
            })
            .collect();
        v.sort_unstable();
        v.hash(h);
    }
    let mut v: Vec<(&String, String)> =
        capsum.iter().map(|(k, c)| (k, format!("{c:?}"))).collect();
    v.sort_unstable();
    v.hash(h);
    let mut v: Vec<(&String, &String)> = prof_as.iter().collect();
    v.sort_unstable();
    v.hash(h);

    // Tables keyed by ops, blocks or values that the encoder does not
    // carry: the passes fill them; at key time they must be empty.
    let empty = [
        ("promoted", promoted.is_empty()),
        ("lt_slices", lt_slices.is_empty()),
        ("lt_root", lt_root.is_empty()),
        ("escape_copies", escape_copies.is_empty()),
        ("homes", homes.is_empty()),
        ("sroa_defer", sroa_defer.is_empty()),
        ("strs", strs.is_empty()),
        ("fmtfast_sites", fmtfast_sites.is_empty()),
        ("frozen", frozen.is_empty()),
        ("noalias", noalias.is_empty()),
        ("fnheat", fnheat.is_empty()),
        ("region_frozen", region_frozen.is_empty()),
        ("region_frozen_op", region_frozen_op.is_empty()),
        ("frozen_regions", frozen_regions.is_empty()),
        ("region_nn_op", region_nn_op.is_empty()),
        ("frozen_loads", frozen_loads.is_empty()),
        ("region_blocks", region_blocks.is_empty()),
        ("region_parent", region_parent.is_empty()),
        ("inline_hist", inline_hist.is_empty()),
        ("inline_hist_nodes", inline_hist_nodes.is_empty()),
        ("region_noalias", region_noalias.is_empty()),
        ("nnargs", nnargs.is_empty()),
        ("opt_skip", opt_skip.is_empty()),
        ("lean_discount", lean_discount.is_empty()),
        ("comb_shape", comb_shape.is_empty()),
        ("inline_carry", inline_carry.is_none()),
        ("inline_hot_copies", inline_hot_copies.is_empty()),
        ("xcgu_out", xcgu_out.is_none()),
        ("xdedup_pre_sig", xdedup_pre_sig.is_empty()),
        ("xdedup_import_alias", xdedup_import_alias.is_empty()),
        ("dead_unopt_ops", dead_unopt_ops.is_empty()),
        ("prof", prof.is_empty()),
        ("prof_bcount", prof_bcount.is_empty()),
        ("icall_sites", icall_sites.is_empty()),
        ("icp_calls", icp_calls.is_empty()),
        ("icp_inlined", icp_inlined.is_empty()),
        ("icp_aliases", icp_aliases.is_empty()),
        ("memop_hints", memop_hints.is_empty()),
        ("prof_edges", prof_edges.is_empty()),
    ];
    for (name, ok) in empty {
        if !ok {
            return Err(name);
        }
    }
    Ok(())
}

/// Entry A: the facts stage A published and the keys stage B adopts.
pub(crate) struct EntryA {
    pub facts: Vec<u8>,
    pub queries: Vec<(String, String)>,
}

fn put_vec(o: &mut Vec<u8>, b: &[u8]) {
    o.extend_from_slice(&(b.len() as u64).to_le_bytes());
    o.extend_from_slice(b);
}

fn take_vec<'a>(r: &mut &'a [u8]) -> Option<&'a [u8]> {
    if r.len() < 8 {
        return None;
    }
    let n = u64::from_le_bytes(r[..8].try_into().ok()?) as usize;
    let rest = &r[8..];
    if rest.len() < n {
        return None;
    }
    let (a, b) = rest.split_at(n);
    *r = b;
    Some(a)
}

impl EntryA {
    fn encode(&self) -> Vec<u8> {
        let mut o = vec![b'A'];
        put_vec(&mut o, &self.facts);
        o.extend_from_slice(&(self.queries.len() as u64).to_le_bytes());
        for (a, b) in &self.queries {
            put_vec(&mut o, a.as_bytes());
            put_vec(&mut o, b.as_bytes());
        }
        o
    }
    fn decode(b: &[u8]) -> Option<Self> {
        let (&tag, mut r) = b.split_first()?;
        if tag != b'A' {
            return None;
        }
        let facts = take_vec(&mut r)?.to_vec();
        if r.len() < 8 {
            return None;
        }
        let n = u64::from_le_bytes(r[..8].try_into().ok()?) as usize;
        r = &r[8..];
        let mut queries = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            let a = String::from_utf8(take_vec(&mut r)?.to_vec()).ok()?;
            let b = String::from_utf8(take_vec(&mut r)?.to_vec()).ok()?;
            queries.push((a, b));
        }
        r.is_empty().then_some(EntryA { facts, queries })
    }
}

fn encode_finished(f: &Finished) -> Vec<u8> {
    let mut o = vec![b'B'];
    put_vec(&mut o, &f.obj);
    put_vec(&mut o, f.ir.as_bytes());
    put_vec(&mut o, f.asm.as_bytes());
    match &f.lto_ir {
        Some(l) => {
            o.push(1);
            put_vec(&mut o, l);
        }
        None => o.push(0),
    }
    o
}

fn decode_finished(b: &[u8]) -> Option<Finished> {
    let (&tag, mut r) = b.split_first()?;
    if tag != b'B' {
        return None;
    }
    let obj = take_vec(&mut r)?.to_vec();
    let ir = String::from_utf8(take_vec(&mut r)?.to_vec()).ok()?;
    let asm = String::from_utf8(take_vec(&mut r)?.to_vec()).ok()?;
    let (&l, mut r2) = r.split_first()?;
    let lto_ir = match l {
        0 => None,
        1 => Some(take_vec(&mut r2)?.to_vec()),
        _ => return None,
    };
    r2.is_empty().then_some(Finished { obj, ir, asm, lto_ir })
}

pub(crate) fn get_a(k: &[u8; 32]) -> Option<EntryA> {
    codecache::blob_get("cgu", k).and_then(|b| EntryA::decode(&b))
}

pub(crate) fn put_a(k: &[u8; 32], e: &EntryA) {
    codecache::blob_put("cgu", k, &e.encode());
}

pub(crate) fn get_b(k: &[u8; 32]) -> Option<Finished> {
    codecache::blob_get("cgu", k).and_then(|b| decode_finished(&b))
}

pub(crate) fn put_b(k: &[u8; 32], f: &Finished) {
    codecache::blob_put("cgu", k, &encode_finished(f));
}

/// Check mode: the stored outputs must be the fresh ones.
pub(crate) fn check_b(name: &str, stored: &Finished, fresh: &Finished) {
    if stored.obj != fresh.obj
        || stored.ir != fresh.ir
        || stored.asm != fresh.asm
        || stored.lto_ir != fresh.lto_ir
    {
        panic!(
            "PLIRON_CGUCACHE_CHECK: CGU {name}: the stored output differs from a fresh compile \
             (object {} vs {} bytes): a key misses an input, or the compile is not \
             deterministic; rebuild cold twice to tell which"
            ,
            stored.obj.len(),
            fresh.obj.len()
        );
    }
    CHECKED.fetch_add(1, Relaxed);
    note("cgucache-checkB", name);
}

/// A stored entry A's facts must be what stage A publishes when it runs.
/// A difference is a key gap: other CGUs may have adopted the stored
/// facts already, so it is fatal whether or not check mode is on.
pub(crate) fn check_facts(name: &str, stored: &EntryA, facts: &[u8], queries: &[(String, String)]) {
    if stored.facts != facts || stored.queries != queries {
        panic!(
            "PLIRON_CGUCACHE: CGU {name}: stage A recomputed facts or adopt keys that differ \
             from its cache entry: key A misses an input (or stage A is not deterministic)"
        );
    }
    CHECKED.fetch_add(1, Relaxed);
    note("cgucache-checkA", name);
}

/// Trace one tier decision as a `pliron::cgucache` event
/// (`PLIRON_TRACE_FILE` turns the tier off: see `BYPASS`).
pub(crate) fn note(what: &str, name: &str) {
    tracing::info!(target: "pliron::cgucache", "{what} {name}");
}

/// One line of counters.
pub(crate) fn stats_line() -> String {
    format!(
        "cgucache hitsA={} hitsB={} misses={} bypassed={} checked={} races={}",
        HITS_A.load(Relaxed),
        HITS_B.load(Relaxed),
        MISSES.load(Relaxed),
        BYPASSED.load(Relaxed),
        CHECKED.load(Relaxed),
        RACES.load(Relaxed)
    )
}
