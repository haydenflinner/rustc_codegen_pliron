//! `PLIRON_XCGU_OUTCOME=<path>` (measurement-only, inert when unset):
//! per-copy-instance fate tracking for the xcgu cross-CGU copies.
//!
//! A copy is constructed serially in modgen before anything knows whether
//! the inliner will use it. This module records, per (CGU, copy symbol):
//! construction size, every successful inline event split by caller kind
//! (copy / non-copy), copy->copy inline edges for transitive propagation,
//! and the end-of-pipeline disposal state. `State::xcgu_out` stays `None`
//! unless the env var is set; every hook is one branch.
//!
//! Rows are appended to `<path>.<pid>` at `finish_b` (both the serial and
//! the pooled path funnel through it). Post-processing classifies:
//!
//! 1. `inlined-real` — at least one direct inline into a non-copy caller;
//! 2. `inlined-scaffold` — no direct real inline, but inlined into a copy
//!    that transitively reaches real code or survives as a called body;
//! 3. `surviving-called` — emitted with live callers at lowering;
//! 4. `home-unused` — converted back to a home import, never reached;
//! 5. `dead-unused` — stripped/freed, never inlined anywhere;
//! 6. `emitted-uncalled` — emitted callerless (link-safety only).

use cranelift_module::Linkage;
use pliron::context::Context;
use pliron::linked_list::ContainsLinkedList;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::state::State;

/// One copy instance in one CGU.
#[derive(Default)]
pub struct CopyRec {
    /// rustc `size_estimate` (MIR statements) at admission.
    pub mir_size: u32,
    /// pliron ops in the freshly built body (pre-optimization).
    pub ops0: u32,
    /// Successful inlines of this copy into non-copy callers.
    pub inl_real: u32,
    /// Successful inlines of this copy into other copies.
    pub inl_copy: u32,
    /// Times the inliner scanned a callsite naming this copy in a
    /// non-copy caller, whatever the verdict. The lazy-construction
    /// ceiling: a copy never scanned anywhere need never have existed.
    pub scan_real: u32,
    /// Same in copy callers.
    pub scan_copy: u32,
}

pub type Edges = FxHashSet<(String, String)>;

#[derive(Default)]
pub struct XcguOut {
    /// Copy symbol -> record. Keys are exactly this CGU's `xcgu_made`.
    pub recs: FxHashMap<String, CopyRec>,
    /// (copy-callee, copy-caller) pairs: callee was inlined into caller,
    /// both `xcgu_made` copies. For transitive propagation in post-processing.
    pub edges: Edges,
}

impl XcguOut {
    /// A copy instance was defined in this CGU.
    pub fn note_define(&mut self, sym: &str, mir_size: u32, ops0: u32) {
        let e = self.recs.entry(sym.to_string()).or_default();
        e.mir_size = mir_size;
        e.ops0 = ops0;
    }

    /// `callee` was inlined into `caller`; `caller_copy`/`callee` kind from
    /// `xcgu_made` membership. Copy-callee events only; copy->copy pairs
    /// also land in `edges`.
    pub fn note_inline(&mut self, callee: &str, caller: &str, caller_copy: bool) {
        if let Some(r) = self.recs.get_mut(callee) {
            if caller_copy {
                r.inl_copy += 1;
            } else {
                r.inl_real += 1;
            }
            if caller_copy {
                self.edges.insert((callee.to_string(), caller.to_string()));
            }
        }
    }

    /// The inliner scanned a callsite naming `callee` in `caller`
    /// (any verdict — accept or reject).
    pub fn note_scan(&mut self, callee: &str, caller_copy: bool) {
        if let Some(r) = self.recs.get_mut(callee) {
            if caller_copy {
                r.scan_copy += 1;
            } else {
                r.scan_real += 1;
            }
        }
    }
}

/// Final disposal of one copy instance.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Final {
    /// In `dead_fns`: stripped/freed, not lowered.
    Dead,
    /// Linkage `Import` again: `home_copies` converted it back.
    Home,
    /// Bodied and lowered, but callerless-marked emit-only.
    EmitUnopt,
    /// Bodied and lowered through the full pipeline.
    Emit,
    /// No `funcs` entry or no body and not otherwise accounted (shouldn't
    /// happen — counted so no copy is silently dropped).
    Gone,
}

impl Final {
    pub fn name(self) -> &'static str {
        match self {
            Final::Dead => "dead",
            Final::Home => "home",
            Final::EmitUnopt => "emitunopt",
            Final::Emit => "emit",
            Final::Gone => "gone",
        }
    }
}

/// Render the per-copy rows (`OUT`) and copy->copy inline edges (`EDGE`)
/// for this CGU, classifying the end-of-pipeline state. Called at
/// `finish_b` entry, after the final `dead_fns`: the call graph is frozen
/// — every later step only lowers.
///
/// End callers are counted over bodied, non-`dead_fns` bodies only, split
/// by the caller's own `xcgu_made` membership. `direct_callee` cannot see
/// every copy-to-copy reference (the reason `xcgu_copies` is protected
/// from stripping), so end-caller counts are a slight undercount —
/// documented, not exact.
pub fn report_rows(ctx: &Context, st: &State) -> String {
    let Some(out) = st.xcgu_out.as_ref().map(|r| r.borrow()) else {
        return String::new();
    };
    // Inverted caller scan: callee-copy sym -> caller syms (bodied,
    // non-dead callers only) plus the copy/non-copy split counts.
    // Caller identities go out as `REF` rows: post-processing derives the
    // caller's copy-ness from the copy table itself and propagates
    // reachability along these refs.
    let mut callers: FxHashMap<&str, (u32, u32, Vec<String>)> = FxHashMap::default();
    for (n, f) in st.funcs.iter() {
        if !crate::has_body(ctx, f.op) || st.dead_fns.contains(n.as_str()) {
            continue;
        }
        let caller_copy = st.xcgu_made.contains(n.as_str());
        let mut hit: FxHashSet<&str> = FxHashSet::default();
        for b in crate::inline::blocks_iter(ctx, f.op) {
            for op in b.deref(ctx).iter(ctx) {
                if let Some(c) = crate::inline::direct_callee(ctx, st, op)
                    && out.recs.contains_key(c.as_str())
                {
                    hit.insert(c.as_str());
                }
            }
        }
        for c in hit {
            let e = callers.entry(c).or_default();
            if caller_copy {
                e.1 += 1;
            } else {
                e.0 += 1;
            }
            e.2.push(n.clone());
        }
    }
    let taken = crate::address_taken(ctx, st);
    let mut s = String::new();
    for (sym, r) in out.recs.iter() {
        let fin = if st.dead_fns.contains(sym.as_str()) {
            Final::Dead
        } else if let Some(f) = st.funcs.get(sym.as_str()) {
            if f.linkage == Linkage::Import {
                Final::Home
            } else if !crate::has_body(ctx, f.op) {
                Final::Gone
            } else if st.dead_unopt.contains(sym.as_str()) {
                Final::EmitUnopt
            } else {
                Final::Emit
            }
        } else {
            Final::Gone
        };
        let (ncr, ncc, list) = callers.get(sym.as_str()).map(|(a, b, l)| (*a, *b, l.clone())).unwrap_or((0, 0, Vec::new()));
        let tk = taken.contains(sym.as_str()) as u32;
        s.push_str(&format!(
            "OUT\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            st.cgu, sym, r.mir_size, r.ops0, r.inl_real, r.inl_copy, fin.name(), ncr, ncc, tk, r.scan_real, r.scan_copy
        ));
        for caller in list {
            s.push_str(&format!("REF\t{}\t{}\t{}\n", st.cgu, sym, caller));
        }
    }
    for (callee, caller) in out.edges.iter() {
        s.push_str(&format!("EDGE\t{}\t{}\t{}\n", st.cgu, callee, caller));
    }
    s
}
