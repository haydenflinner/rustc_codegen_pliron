//! Crate-disambiguator canonicalization of rustc v0 symbol names, for
//! stepcache key stability across local-crate edits.
//!
//! rustc embeds a crate disambiguator (`Cs<base62>_` at a crate-root
//! path of a v0 mangling) in every crate-local symbol. The
//! disambiguator hashes the crate name and `-Cmetadata`, NOT the
//! content — measured on this toolchain it is byte-stable across
//! in-place dev-loop edits (comment or body), so it does not itself
//! invalidate edit recompile keys. But it renames wholesale when the
//! metadata or crate instance changes (multi-instance workspaces,
//! `-Cmetadata` flips), and keyed verbatim it is pure noise either
//! way: it carries no meaning a pipeline step can act on. `Canon`
//! rewrites the disambiguators found in the compiled function's own
//! mangled name to marker bytes, so keys name the logical symbol
//! identity exactly. Proven end-to-end: identical content compiled
//! under two `-Cmetadata` values (every local symbol renamed) hits
//! 203/203 with byte-identical objects (target/stepcacheunlock-report.md).
//!
//! Why scan `p.fname` for every long `Cs<base62>_`: the local crate's
//! hash shows up in a function's own mangling in several positions —
//! - the first crate-root of a plain local function
//!   (`_RNvCsiTw3bzvxL0m_6shapes11use_closure`),
//! - the trailing instantiating-crate path of a foreign shim
//!   (`_RINvNtCs.._3std2rt10lang_startuECs8457kzxXOnc_6shapes`),
//! - nested inside generic arguments for shims parameterized by local
//!   types (`...NCNvCsiTw3bzvxL0m_6shapes13std_shim_user0E...`), where
//!   later occurrences may be backrefs — but a backref's target is
//!   always an earlier verbatim occurrence, so scanning catches it.
//! Any position not covered leaves the local hash in keys and costs
//! hit rate (never correctness). Foreign hashes the scan picks up are
//! stable across edits anyway: stripping them is hit-rate-neutral and
//! — because each pattern rewrites to a DISTINCT marker byte — loses
//! no disambiguation power (two same-named crate instances keep
//! distinct canonical forms unless both hashes were in the set, which
//! cannot happen for one function's own mangling in practice; and even
//! then they'd canonicalize to distinct markers).
//!
//! Correctness arguments (this is a wrong-code machine if wrong):
//!
//! - **Fail-closed**: anything unrecognized yields an empty pattern
//!   set = identity, exactly the pre-change behavior — hit rate
//!   suffers, correctness never does. False-positive patterns
//!   (identifier bytes mimicking `Cs<base62>_`) rewrite consistently
//!   for the same logical function and stay injective, so even they
//!   are hit-rate noise, not correctness hazards.
//! - **Injectivity**: `apply` replaces every occurrence of each fixed
//!   pattern (`Cs` + >=4 base62 + `_`) with a distinct single control
//!   byte `\x01..` that never appears in real rustc symbols (v0 is
//!   alphanumeric/`_` ASCII). In any rewritten output the control-byte
//!   positions mark exactly the replaced regions and identify the
//!   pattern, so the rewrite has a unique inverse — two distinct real
//!   symbols can never share a canonical form. This holds *whatever*
//!   patterns are chosen: extraction quality affects hit rate only.
//! - **Only hashes present in the function's own name strip.** The
//!   local crate's disambiguator is the one that can rename for the
//!   same logical function, and `p.fname` is ground truth for it. A plain foreign shim
//!   whose mangling mentions no local types keeps callee hashes
//!   verbatim — hit-rate loss in a rare case, never wrong.
//!
//! Legacy-mangled (`_ZN...`) or non-mangled names contain no v0
//! disambiguator patterns and get the identity treatment: stable
//! across processes but edit-sensitive, i.e. today's behavior.

use std::borrow::Cow;

/// Maximum distinct patterns stripped per function (markers `\x01..`).
/// Real manglings name a handful of crates; excess is hit-rate loss.
const MAX_PATS: usize = 8;

/// Minimum base62 digits accepted as a disambiguator. rustc's crate
/// hashes encode to ~11 chars; the floor keeps accidental short
/// identifier fragments out while staying hit-rate-safe — a missed
/// short hash is stable-key loss, never wrongness.
const MIN_DIGITS: usize = 4;

/// Scan `fname` for v0 crate-root disambiguators: literal `Cs`, at
/// least MIN_DIGITS base62 digits, `_` terminator. Returns them in
/// order of first occurrence, deduplicated. Positional order is what
/// makes pattern→marker assignment consistent across recompiles of
/// the same logical function: a `-Cmetadata` change rewrites the
/// hash's digits but not the mangling's structure, so the scan order
/// is stable.
fn scan_pats(fname: &str) -> Vec<String> {
    // Cheap gate: only v0 symbols carry this encoding at all. Legacy
    // or bare names scan to empty either way; this documents intent.
    if !(fname.starts_with("_R") || fname.starts_with('R')) {
        return Vec::new();
    }
    let b = fname.as_bytes();
    let mut pats: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i + 4 < b.len() && pats.len() < MAX_PATS {
        if b[i] == b'C' && b[i + 1] == b's' {
            let mut j = i + 2;
            while j < b.len() && b[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - (i + 2) >= MIN_DIGITS && j < b.len() && b[j] == b'_' {
                let pat = &fname[i..=j];
                if !pats.iter().any(|p| p == pat) {
                    pats.push(pat.to_string());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    pats
}

/// Per-function canonicalizer: rewrite the crate disambiguators found
/// in the compiled function's own mangled name, in every keyed symbol.
/// Empty pattern set = identity (non-v0 name, parse doubt). Pattern at
/// scan position k rewrites to control byte `k+1` — distinct per
/// pattern, impossible in real input — which is what keeps the
/// multi-pattern rewrite injective (see module docs).
pub struct Canon(Vec<String>);

impl Canon {
    pub fn of(fname: &str) -> Canon {
        Canon(scan_pats(fname))
    }

    /// Canonical form of `name` under this function's strip patterns.
    /// Borrows whenever nothing strips (the common case: foreign
    /// symbols, verbatim mode).
    pub fn apply<'x>(&self, name: &'x str) -> Cow<'x, str> {
        if self.0.is_empty() {
            return Cow::Borrowed(name);
        }
        let mut out: Cow<'x, str> = Cow::Borrowed(name);
        for (k, pat) in self.0.iter().enumerate() {
            if out.contains(pat.as_str()) {
                let mark = char::from_u32(k as u32 + 1).unwrap();
                out = Cow::Owned(out.replace(pat.as_str(), &mark.to_string()));
            }
        }
        out
    }
}
