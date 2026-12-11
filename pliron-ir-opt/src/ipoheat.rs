//! Static call-frequency heat propagation (opt-in `PLIRON_IPOHEAT=1`).
//!
//! A callee inherits frequency evidence from its visible direct callers. Heat
//! 1 is neutral: one entry-frequency unit for a visible function body, while
//! a missing fact is 0. A call at natural-loop depth `d` in a caller whose own
//! entry heat is `h` contributes `h + d` at the callee's entry, so the first
//! loop crossing is heat 2. Function entry heat is the
//! maximum over its callsites. Acyclic edges add the site's loop depth;
//! edges inside a recursive SCC only distribute externally established heat
//! (and a bounded one-shot loop-depth contribution), never bootstrap heat
//! from recursion itself. The lattice is capped at [`CAP`], so positive
//! cycles still reach a finite fixed point; it is profitability information
//! only.
//!
//! Scope is deliberately the CGU-local post-inline direct call graph. Bodiless
//! imports, unresolved indirect calls and callers/callees in sibling CGUs add
//! no edge. Missing edges under-estimate heat (the conservative direction for
//! SROA's memory-resident movewhole rule); they never affect correctness.
//!
//! Real execution counts (`PLIRON_PGO_USE`) override the static lattice per
//! function where a fingerprint-matched profile record exists — the documented
//! correct source for frequency information that static analysis provably
//! cannot supply (frequency separation in recursive code is a workload
//! property). `PLIRON_IPOHEAT_PGO=0` ablates the overlay. MEASURED NEGATIVE
//! (target/pgoheat-report.md, 2026-11-28): the overlay correctly identifies
//! the per-character parse helpers static analysis cannot (20 exact
//! whole->split flips, zero wrong ones) and still does not help — the
//! whole-vs-split tradeoff is a per-entry copies x pieces vs accesses ratio
//! that invocation frequency cancels out of, so frequency is the wrong input
//! for this consumer. Kept as opt-in measurement infrastructure; do not
//! default-on.

use pliron::context::Context;
use pliron::linked_list::ContainsLinkedList;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::inline::{blocks, direct_callee};
use crate::state::State;
use crate::{Syms, bodied};

/// Maximum propagated heat. The small scale is neutral (1), one loop
/// crossing (2), nested/inherited hot evidence (3), and saturated deeply
/// nested frequency evidence (4), keeping the lattice height tiny.
pub const CAP: u32 = 4;

/// One function's entry heat: a small saturating loop-depth-like integer,
/// joined by max across callsites.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Heat(pub u32);

impl PartialOrd for Heat {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.0.cmp(&o.0))
    }
}

impl ascent::Lattice for Heat {
    fn meet_mut(&mut self, o: Self) -> bool {
        let old = self.0;
        self.0 = self.0.min(o.0);
        self.0 != old
    }
    fn join_mut(&mut self, o: Self) -> bool {
        let old = self.0;
        self.0 = self.0.max(o.0);
        self.0 != old
    }
}

#[inline]
fn bump(h: u32, d: u32) -> Heat {
    Heat(h.saturating_add(d).min(CAP))
}

ascent::ascent! {
    /// Entry heat as a least fixed point. Function ids index `Syms`.
    struct IpoHeat;
    /// Functions with a body visible in this CGU.
    relation func(u32);
    /// A direct call edge `(caller, callee, natural-loop depth at the site,
    /// whether caller and callee are in the same recursive SCC)`.
    relation edge(u32, u32, u32, bool);

    lattice heat(u32, Heat);
    heat(f, Heat(1)) <-- func(f);
    heat(c, bump(*h, *d)) <-- edge(f, c, d, false), heat(f, ?Heat(h));
    // A recursive edge is not another static nesting dimension: once the SCC
    // has external frequency evidence, distribute it and account for the
    // edge's own loop depth once. With no external evidence the edge must not
    // bootstrap the SCC, or every recursive descent/clone cycle would become
    // hot merely because it is recursive.
    heat(c, Heat((*h).max(*d).min(CAP))) <-- edge(f, c, d, true), heat(f, ?Heat(h)), if *h > 1;
}

/// Whether the CFG formed by terminator and invoke edges has any directed
/// cycle. If not, every natural-loop depth is zero; this is a compile-time
/// prefilter only and never changes the answer for cyclic CFGs.
fn cfg_cyclic(
    ctx: &Context,
    st: &State,
    bs: &[pliron::context::Ptr<pliron::basic_block::BasicBlock>],
) -> bool {
    let ix: FxHashMap<_, usize> = bs.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let succ: Vec<Vec<usize>> = bs
        .iter()
        .map(|&b| {
            crate::domcheck::succs(ctx, st, b)
                .into_iter()
                .filter_map(|s| ix.get(&s).copied())
                .collect()
        })
        .collect();
    const UNSEEN: u8 = 0;
    const OPEN: u8 = 1;
    const DONE: u8 = 2;
    let mut color = vec![UNSEEN; bs.len()];
    for root in 0..bs.len() {
        if color[root] != UNSEEN {
            continue;
        }
        color[root] = OPEN;
        let mut dfs = vec![(root, 0usize)];
        while let Some(&mut (v, ref mut k)) = dfs.last_mut() {
            if let Some(&w) = succ[v].get(*k) {
                *k += 1;
                if color[w] == OPEN {
                    return true;
                }
                if color[w] == UNSEEN {
                    color[w] = OPEN;
                    dfs.push((w, 0));
                }
                continue;
            }
            color[v] = DONE;
            dfs.pop();
        }
    }
    false
}

/// Edges whose endpoints belong to one recursive call-graph SCC (including a
/// self-recursive singleton). Ids are dense in `edges`; functions with no
/// direct visible edges cannot participate in a cyclic edge.
fn cyclic_edges(edges: &[(u32, u32, u32)]) -> FxHashSet<(u32, u32)> {
    let n = edges
        .iter()
        .flat_map(|&(f, c, _)| [f, c])
        .max()
        .map_or(0, |x| x as usize + 1);
    let mut succ = vec![Vec::<usize>::new(); n];
    for &(f, c, _) in edges {
        succ[f as usize].push(c as usize);
    }
    const UNSEEN: u32 = u32::MAX;
    let (mut index, mut low) = (vec![UNSEEN; n], vec![0u32; n]);
    let mut on = vec![false; n];
    let (mut stack, mut next) = (Vec::new(), 0u32);
    // Every SCC gets a distinct component id, including singletons. A
    // singleton is cyclic only when it has a self edge.
    let mut comp = vec![UNSEEN; n];
    let mut nscc = 0u32;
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
            if let Some(&(p, _)) = dfs.last() {
                low[p] = low[p].min(low[v]);
            }
            if low[v] == index[v] {
                loop {
                    let w = stack.pop().unwrap();
                    on[w] = false;
                    comp[w] = nscc;
                    if w == v {
                        break;
                    }
                }
                nscc += 1;
            }
        }
    }
    edges
        .iter()
        .filter(|&&(f, c, _)| f == c || comp[f as usize] == comp[c as usize])
        .map(|&(f, c, _)| (f, c))
        .collect()
}

/// Map a profiled entry count onto the heat lattice (pure, unit-tested).
///
/// `entry` is the function's entry count from a matched profile record,
/// `hot` the profile's hot count (the 99%-coverage block threshold — a
/// scale-invariant hotness line: training reps multiply every count
/// alike, and the ratio is what matters). The lattice is effectively
/// binary at the consumer (`effective_depth` discounts two levels, so
/// only heat >= 3 heats a
/// depth-0 access): the bands are hot (>= hot), nearly-hot (within a
/// factor 4 — entry counts of once-per-iteration helpers sit below the
/// inner-loop block counts that dominate the hot threshold by roughly
/// the loop trip count), ran-but-not-hot (2, neutral), and
/// trained-never-entered (1, cold-neutral). Saturating arithmetic
/// throughout: counts are u64 and the fuzzer catches overflows.
///
/// The COLDFN doctrine shapes the contract: a function absent from the
/// profile is no-information and the caller keeps the static lattice
/// heat instead (this function is never even consulted); a function
/// present with entry 0 never ran in training. For this consumer the
/// cold direction is byte-favorable and dynamically conservative only
/// if training was representative — the same bet every PGO consumer
/// makes, and the reason the profile must be trained on the workload.
pub fn count_heat(entry: u64, hot: u64) -> u32 {
    if entry == 0 {
        return 1;
    }
    if entry >= hot {
        return CAP;
    }
    // Within a factor 4 of hot: nearly-hot. `hot` is a block-count
    // statistic dominated by innermost loop bodies; a helper entered
    // once per iteration of such a loop sits below it by the trip count.
    if entry.saturating_mul(4) >= hot {
        return 3;
    }
    2
}

/// Compute CGU-local function-entry heat into `State::fnheat`.
// r[impl iropt.ipo.heat]
pub fn run(ctx: &Context, st: &mut State) {
    let start = std::time::Instant::now();
    st.fnheat.clear();
    let bodied = bodied(ctx, st);
    let bset: FxHashSet<&str> = bodied.iter().map(String::as_str).collect();
    let mut ids = Syms::default();
    let mut p = IpoHeat::default();
    for s in &bodied {
        p.func.push((ids.id(s),));
    }
    let mut edges = Vec::new();
    for s in &bodied {
        let f = ids.id(s);
        let fop = st.funcs[s].op;
        let bs = blocks(ctx, fop);
        // Leaf functions need no CFG analysis at all. Collect their direct
        // call sites first; only callers that can propagate heat pay for the
        // dominator/loop-depth memo.
        let mut sites = Vec::new();
        for &b in &bs {
            for op in b.deref(ctx).iter(ctx) {
                if pliron::operation::Operation::is_op::<pliron_llvm::ops::CallOp>(op, ctx)
                    && let Some(c) = direct_callee(ctx, st, op)
                    && bset.contains(c.as_str())
                {
                    sites.push((op, c.clone()));
                }
            }
        }
        if sites.is_empty() {
            continue;
        }
        // Most leaf-ish/straight-line functions have an acyclic CFG. A cheap
        // DFS exact for "no CFG cycle" avoids paying for dominators and
        // natural-loop reconstruction just to answer depth 0 at every call.
        let depths = if cfg_cyclic(ctx, st, &bs) {
            crate::domcheck::Dom::new(ctx, st, fop)
                .map(|d| d.loop_depths(ctx, st))
                .unwrap_or_default()
        } else {
            FxHashMap::default()
        };
        for (op, c) in sites {
            let d = op
                .deref(ctx)
                .get_parent_block()
                .and_then(|b| depths.get(&b).copied())
                .unwrap_or(0)
                .min(CAP);
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::ipoheat", tracing::Level::INFO)
            {
                tracing::info!(target: "pliron::ipoheat", "edge {} -> {} depth {d}", s, c);
            }
            edges.push((f, ids.id(&c), d));
        }
    }
    let cyclic = cyclic_edges(&edges);
    for &(f, c, d) in &edges {
        p.edge.push((f, c, d, cyclic.contains(&(f, c))));
    }
    p.run();
    let byid: FxHashMap<u32, u32> = p.heat.iter().map(|(f, h)| (*f, h.0)).collect();
    // Real execution counts override the static lattice where the profile
    // has information (`PLIRON_IPOHEAT_PGO=0` ablates: pure static heat in
    // a profile build). Per the COLDFN doctrine the override is per
    // function: a matched profile record is frequency evidence, its
    // absence is no-information and keeps the static answer — never
    // coldness. `st.prof` holds only fingerprint-matched records, so a
    // stale or uninstantiated body falls back the same way.
    let counts_on = !crate::env_is("PLIRON_IPOHEAT_PGO", "0") && st.prof_hot.is_some();
    let hot = st.prof_hot.unwrap_or(0);
    let trace_on = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::ipoheat", tracing::Level::INFO);
    let mut ncounted = 0usize;
    let mut hist = [0usize; CAP as usize + 1];
    for s in &bodied {
        let fop = st.funcs[s].op;
        let sh = byid.get(&ids.id(s)).copied().unwrap_or(0).min(CAP);
        let mut h = sh;
        if counts_on
            && let Some(pf) = st.prof.get(fop)
            && let Some(&entry) = pf.blocks.first()
        {
            h = count_heat(entry, hot);
            ncounted += 1;
            if trace_on && h != sh {
                tracing::info!(target: "pliron::ipoheat",
                    "count-heat {s}: entry {entry} hot {hot} -> {h} (static {sh})");
            }
        }
        hist[h as usize] += 1;
        if h > 1 {
            st.fnheat.insert(fop, h);
        }
        crate::dump_fact("ipoheat", s, &h);
    }
    pliron_cfg::trace(
        "ipoheat-fixpoint",
        start.elapsed().as_secs_f64() * 1e3,
        &st.cgu,
    );
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats",
            "ipoheat {}: {} bodies ({} profiled), heat hist 0..{} {:?}, {} above-neutral",
            st.cgu,
            bodied.len(),
            ncounted,
            CAP,
            hist,
            hist.iter().skip(2).sum::<usize>()
        );
    }
}

/// Effective movewhole depth of an access at local loop depth `d` in a
/// function entered with heat `h`. The first IPO loop crossing is discounted:
/// unlike a local depth, entry heat is an upper bound over a partial,
/// branch-insensitive call graph. Kept separate for the consumer's unit test;
/// saturation is in the depth domain before `base^d` caps at 8.
#[inline]
pub fn effective_depth(d: u32, h: u32) -> u32 {
    d.saturating_add(h.saturating_sub(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline::{blocks, ops};
    use crate::state::{Exts, FuncInfo};
    use cranelift_module::Linkage;
    use pliron::builtin::op_interfaces::SymbolOpInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::operation::Operation;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;

    fn analyze(input: &str) -> State {
        let ctx = &mut Context::new();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let mut st = State::default();
        for fop in blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
        {
            let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = f.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: f.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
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
        }
        run(ctx, &mut st);
        st
    }

    fn heat(st: &State, sym: &str) -> u32 {
        st.fnheat.get(&st.funcs[sym].op).copied().unwrap_or(0)
    }

    /// A depth-0 call does not create heat; a call in a depth-1 loop heats
    /// the callee, and that heat transfers through the callee's depth-0 calls.
    #[test]
    fn depth_transfers_through_call_chain() {
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @leaf: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            llvm.return
          };
          llvm.func @mid: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            c = llvm.call @leaf () : llvm.func <llvm.void () variadic = false>;
            llvm.return
          };
          llvm.func @cold: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            c = llvm.call @mid () : llvm.func <llvm.void () variadic = false>;
            llvm.return
          };
          llvm.func @hot: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^e(x: builtin.integer i1):
            llvm.br ^loop()
          ^loop():
            c = llvm.call @mid () : llvm.func <llvm.void () variadic = false>;
            llvm.cond_br if x ^loop() else ^out()
          ^out():
            llvm.return
          }
        }"#;
        let st = analyze(input);
        assert_eq!(heat(&st, "mid"), 2);
        assert_eq!(heat(&st, "leaf"), 2);
        assert_eq!(heat(&st, "hot"), 0, "depth-0 calls do not seed heat");
    }

    /// The join over sibling callsites is max, not a sum: two independent
    /// depth-1 callers still make depth-1 evidence.
    #[test]
    fn callsite_join_is_max() {
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @leaf: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            llvm.return
          };
          llvm.func @a: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^e(x: builtin.integer i1):
            llvm.br ^loop()
          ^loop():
            c = llvm.call @leaf () : llvm.func <llvm.void () variadic = false>;
            llvm.cond_br if x ^loop() else ^out()
          ^out():
            llvm.return
          };
          llvm.func @b: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^e(x: builtin.integer i1):
            llvm.br ^loop()
          ^loop():
            c = llvm.call @leaf () : llvm.func <llvm.void () variadic = false>;
            llvm.cond_br if x ^loop() else ^out()
          ^out():
            llvm.return
          }
        }"#;
        let st = analyze(input);
        assert_eq!(heat(&st, "leaf"), 2);
    }

    /// A mutually recursive SCC terminates. Once one member is seeded from a
    /// loop, depth-0 recursion preserves the heat exactly: recursion alone
    /// does not manufacture deeper loop evidence.
    #[test]
    fn cycles_preserve_seeded_heat() {
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @ra: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            c = llvm.call @rb () : llvm.func <llvm.void () variadic = false>;
            llvm.return
          };
          llvm.func @rb: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            c = llvm.call @ra () : llvm.func <llvm.void () variadic = false>;
            llvm.return
          };
          llvm.func @seed: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^e(x: builtin.integer i1):
            llvm.br ^loop()
          ^loop():
            c = llvm.call @ra () : llvm.func <llvm.void () variadic = false>;
            llvm.cond_br if x ^loop() else ^out()
          ^out():
            llvm.return
          }
        }"#;
        let st = analyze(input);
        assert_eq!(heat(&st, "ra"), 2);
        assert_eq!(heat(&st, "rb"), 2);
    }

    /// A positive-depth recursive edge cannot bootstrap heat with no external
    /// caller evidence. Recursion multiplies dynamically; it is not another
    /// static loop-nesting dimension.
    #[test]
    fn recursive_loop_edge_does_not_bootstrap() {
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @rec: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^e(x: builtin.integer i1):
            llvm.br ^loop()
          ^loop():
            c = llvm.call @rec () : llvm.func <llvm.void () variadic = false>;
            llvm.cond_br if x ^loop() else ^out()
          ^out():
            llvm.return
          }
        }"#;
        let st = analyze(input);
        assert_eq!(heat(&st, "rec"), 0);
    }

    /// The count mapping: zero count is cold-neutral, hot is the cap,
    /// the nearly-hot band reaches a factor 4 below the hot count, and
    /// the arithmetic saturates instead of wrapping.
    #[test]
    fn count_heat_bands() {
        assert_eq!(count_heat(0, 1000), 1, "trained-never-entered is cold-neutral");
        assert_eq!(count_heat(1, 1000), 2, "ran but far below hot is neutral");
        assert_eq!(count_heat(249, 1000), 2);
        assert_eq!(count_heat(250, 1000), 3, "within 4x of hot is nearly-hot");
        assert_eq!(count_heat(999, 1000), 3);
        assert_eq!(count_heat(1000, 1000), CAP, "at the hot count is hot");
        assert_eq!(count_heat(u64::MAX, 1000), CAP);
        // Saturation: entry*4 must not wrap below hot.
        assert_eq!(count_heat(u64::MAX / 2, u64::MAX), 3, "half of hot is nearly-hot, not hot");
        assert_eq!(count_heat(1 << 60, 1 << 62), 3, "exactly hot/4 is inside the band");
        assert_eq!(count_heat(1, u64::MAX), 2);
        // A degenerate hot count of 0/1 still never wraps or panics.
        assert_eq!(count_heat(0, 0), 1);
        assert_eq!(count_heat(1, 0), CAP);
    }

    /// Heat is additive at one site before saturation and never wraps.
    #[test]
    fn effective_depth_saturates() {
        assert_eq!(effective_depth(0, 0), 0);
        assert_eq!(
            effective_depth(0, 1),
            0,
            "neutral inherited heat has no effect"
        );
        assert_eq!(
            effective_depth(0, 2),
            0,
            "single-crossing IPO evidence is only warm"
        );
        assert_eq!(effective_depth(0, 3), 1, "stronger IPO heat is hot");
        assert_eq!(effective_depth(1, 4), 3);
        assert_eq!(effective_depth(u32::MAX, 1), u32::MAX);
    }
}
