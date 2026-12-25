//! Debug check (`PLIRON_CHECK_DOM=1`): after a pass, every operand's
//! definition must dominate its use. Reports the first violation per function.

use crate::has_body;
use crate::inline::{blocks, ops};
use crate::state::State;
use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::operation::Operation;
use pliron::value::DefiningEntity;
use rustc_hash::FxHashMap;

pub fn run(ctx: &Context, st: &State, pass: &str) {
    if !crate::env_set("PLIRON_CHECK_DOM") {
        return;
    }
    for (name, f) in &st.funcs {
        if has_body(ctx, f.op)
            && let Some(e) = check(ctx, st, f.op).or_else(|| mid_invoke(ctx, st, f.op))
        {
            if pliron_cfg::tracing_on() {
                tracing::error!(target: "pliron::domcheck", "domcheck after {pass}: {name}: {e}")
            };
        }
    }
}

/// An invoke must end its block (`call; br then`): ops after it run only
/// on the normal-return path, but block-level dominance would credit them
/// to the landing pad too.
fn mid_invoke(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<String> {
    for b in blocks(ctx, f) {
        let os = ops(ctx, b);
        for (i, &op) in os.iter().enumerate() {
            if st.invokes.get(op).is_some() && !st.invokes.may_be_in(ctx, b) {
                return Some(format!(
                    "invoke {} in a block whose tag count says it holds none",
                    pliron::operation::OpDbg { op, ctx }
                ));
            }
            if st.invokes.get(op).is_some() && i + 2 != os.len() {
                return Some(format!(
                    "invoke {} has {} ops after it before the terminator; next: {}",
                    pliron::operation::OpDbg { op, ctx },
                    os.len().saturating_sub(i + 2),
                    os.get(i + 1)
                        .map(|&n| pliron::operation::OpDbg { op: n, ctx }.to_string())
                        .unwrap_or_default()
                ));
            }
        }
    }
    None
}

pub(crate) fn succs(ctx: &Context, st: &State, b: Ptr<BasicBlock>) -> Vec<Ptr<BasicBlock>> {
    let mut v = Vec::new();
    succs_into(ctx, st, b, &mut v);
    v
}

/// `succs`, appended to `v` (same order): callers that visit many blocks
/// reuse one buffer instead of allocating a list per block.
pub(crate) fn succs_into(
    ctx: &Context,
    st: &State,
    b: Ptr<BasicBlock>,
    v: &mut Vec<Ptr<BasicBlock>>,
) {
    // An invoke is a non-terminator CallOp (`call; br then`) whose landing
    // pad lives in `st.invokes`, so every op is looked up; successor lists
    // live only on the terminator. Checking just the terminator left every
    // pad "unreachable": sroa-fwd then forwarded a store into cleanup code
    // the unwind edge reaches around it (scraper/selectors, 2026-10-22).
    // `push`, not `extend(Option)` (a `reserve` call per op); no walk at
    // all when the block holds no invoke (`Invokes::may_be_in`); the terminator is the list's tail,
    // not a second walk.
    let bb = b.deref(ctx);
    if st.invokes.may_be_in(ctx, b) {
        for op in bb.iter(ctx) {
            if let Some(&(l, _)) = st.invokes.get(op) {
                v.push(l);
            }
        }
    }
    if let Some(t) = bb.get_tail() {
        v.extend(t.deref(ctx).successors(ctx));
    }
}

fn check(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<String> {
    let bs = blocks(ctx, f);
    let dom = Dom::new(ctx, st, f)?;
    let post = &dom.order;
    let dominates = |a: usize, b: usize| dom.dom_idx(a, b);
    let all: FxHashMap<Ptr<BasicBlock>, usize> =
        bs.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    for (bi, &b) in post.iter().enumerate() {
        let bops = ops(ctx, b);
        let pos: FxHashMap<Ptr<Operation>, usize> =
            bops.iter().enumerate().map(|(i, &o)| (o, i)).collect();
        for (oi, &op) in bops.iter().enumerate() {
            for v in op.deref(ctx).operands(ctx) {
                let (db, before) = match v.defining_entity() {
                    DefiningEntity::Op(d) => {
                        let Some(db) = d.deref(ctx).get_parent_block() else {
                            continue;
                        };
                        (db, pos.get(&d).is_some_and(|&p| p < oi))
                    }
                    DefiningEntity::Block(db) => (db, true),
                };
                let ok = if db == b {
                    before
                } else {
                    dom.rpo_idx(db).is_some_and(|d| dominates(d, bi))
                };
                if !ok {
                    let what = match v.defining_entity() {
                        DefiningEntity::Op(d) => Operation::get_opid(d, ctx).to_string(),
                        DefiningEntity::Block(_) => "block arg".to_string(),
                    };
                    return Some(format!(
                        "`{}` in block #{} uses {what} from block #{:?} (reachable: {})",
                        Operation::get_opid(op, ctx),
                        all.get(&b).copied().unwrap_or(usize::MAX),
                        dom.rpo_idx(db),
                        dom.rpo_idx(db).is_some()
                    ));
                }
            }
        }
    }
    None
}

/// Dominator tree over the blocks reachable from the entry (counting invoke
/// landing-pad edges).
pub struct Dom {
    /// Reachable blocks in reverse post-order.
    pub order: Vec<Ptr<BasicBlock>>,
    /// block → local ordinal (covers every `blocks` entry plus any
    /// successor outside region 0 the DFS can still reach).
    ord: FxHashMap<Ptr<BasicBlock>, usize>,
    /// ordinal → position in `order` (usize::MAX = unreachable).
    rpo_of: Vec<usize>,
    idom: Vec<usize>,
}

impl Dom {
    pub fn new(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<Dom> {
        let mut bs = blocks(ctx, f);
        let entry = *bs.first()?;
        // Local ordinals keep the DFS state (seen/smap) dense — one
        // ptr→ord map replaces a `seen` set + a `smap` hash map. A
        // successor `blocks` didn't list (terminator pointing outside
        // region 0) still gets a fresh ordinal, matching the old
        // open-addressing behavior.
        let mut ord: FxHashMap<Ptr<BasicBlock>, usize> =
            bs.iter().enumerate().map(|(i, &b)| (b, i)).collect();
        let mut seen: Vec<bool> = vec![false; bs.len()];
        // Successor lists in one flat buffer: block ordinal `o`'s list is
        // `sflat[srange[o].0..srange[o].1]` (filled when the DFS first
        // sees `o`, so the lists of distinct blocks never interleave).
        let mut sflat: Vec<Ptr<BasicBlock>> = Vec::with_capacity(2 * bs.len());
        let mut srange: Vec<(u32, u32)> = vec![(0, 0); bs.len()];
        let get_ord = |ord: &mut FxHashMap<Ptr<BasicBlock>, usize>,
                           bs: &mut Vec<Ptr<BasicBlock>>,
                           seen: &mut Vec<bool>,
                           srange: &mut Vec<(u32, u32)>,
                           b: Ptr<BasicBlock>| {
            match ord.get(&b) {
                Some(&o) => o,
                None => {
                    let o = bs.len();
                    bs.push(b);
                    ord.insert(b, o);
                    seen.push(false);
                    srange.push((0, 0));
                    o
                }
            }
        };
        let fill = |sflat: &mut Vec<Ptr<BasicBlock>>, b: Ptr<BasicBlock>| {
            let s0 = sflat.len() as u32;
            succs_into(ctx, st, b, sflat);
            (s0, sflat.len() as u32)
        };
        // Reverse post-order over reachable blocks. Successor lists are
        // memoized: the DFS needs each block's once, and the `preds`
        // build below needs them all again — `succs` walks the block's
        // linked-list ops, so a second call doubles the pass's scan cost.
        let mut post: Vec<usize> = Vec::new();
        let eord = get_ord(&mut ord, &mut bs, &mut seen, &mut srange, entry);
        srange[eord] = fill(&mut sflat, entry);
        seen[eord] = true;
        let mut stack = vec![(eord, 0usize)];
        while let Some(&(bo, i)) = stack.last() {
            let (s0, s1) = srange[bo];
            match (s0 as usize + i < s1 as usize).then(|| sflat[s0 as usize + i]) {
                Some(n) => {
                    stack.last_mut().unwrap().1 += 1;
                    let no = get_ord(&mut ord, &mut bs, &mut seen, &mut srange, n);
                    if !seen[no] {
                        seen[no] = true;
                        srange[no] = fill(&mut sflat, n);
                        stack.push((no, 0));
                    }
                }
                None => {
                    post.push(bo);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let mut rpo_of = vec![usize::MAX; bs.len()];
        for (i, &o) in post.iter().enumerate() {
            rpo_of[o] = i;
        }
        // Predecessors in one flat array (CSR), each block's in the order
        // the per-block `Vec`s got them: no allocation per block.
        let n = post.len();
        let mut tgt: Vec<usize> = Vec::new();
        let mut pstart = vec![0usize; n + 1];
        let smap = |o: usize| &sflat[srange[o].0 as usize..srange[o].1 as usize];
        for &o in &post {
            for &s in smap(o) {
                let t = rpo_of[ord[&s]];
                tgt.push(t);
                pstart[t + 1] += 1;
            }
        }
        for b in 0..n {
            pstart[b + 1] += pstart[b];
        }
        let mut fill = pstart.clone();
        let mut pflat = vec![0usize; tgt.len()];
        let mut e = 0;
        for (i, &o) in post.iter().enumerate() {
            for _ in 0..smap(o).len() {
                let t = tgt[e];
                e += 1;
                pflat[fill[t]] = i;
                fill[t] += 1;
            }
        }
        let preds = |b: usize| &pflat[pstart[b]..pstart[b + 1]];
        let order: Vec<Ptr<BasicBlock>> = post.iter().map(|&o| bs[o]).collect();
        let mut idom = vec![usize::MAX; post.len()];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..post.len() {
                let mut new = usize::MAX;
                for &p in preds(b) {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    new = if new == usize::MAX {
                        p
                    } else {
                        let (mut x, mut y) = (new, p);
                        while x != y {
                            while x > y {
                                x = idom[x];
                            }
                            while y > x {
                                y = idom[y];
                            }
                        }
                        x
                    };
                }
                if new != idom[b] {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        Some(Dom {
            order,
            ord,
            rpo_of,
            idom,
        })
    }

    /// `b`'s position in `order` — None when unreachable or unknown.
    pub(crate) fn rpo_idx(&self, b: Ptr<BasicBlock>) -> Option<usize> {
        let &o = self.ord.get(&b)?;
        (self.rpo_of[o] != usize::MAX).then_some(self.rpo_of[o])
    }

    /// Whether `b` is reachable from the entry (was `idx.contains_key`).
    pub fn contains(&self, b: Ptr<BasicBlock>) -> bool {
        self.rpo_idx(b).is_some()
    }

    pub(crate) fn dom_idx(&self, a: usize, mut b: usize) -> bool {
        while b > a {
            b = self.idom[b];
        }
        b == a
    }

    /// Whether reachable block `a` dominates reachable block `b`.
    pub fn dominates(&self, a: Ptr<BasicBlock>, b: Ptr<BasicBlock>) -> bool {
        match (self.rpo_idx(a), self.rpo_idx(b)) {
            (Some(a), Some(b)) => self.dom_idx(a, b),
            _ => false,
        }
    }

    /// Immediate dominator of a reachable block (None for the entry).
    pub fn idom(&self, b: Ptr<BasicBlock>) -> Option<Ptr<BasicBlock>> {
        let i = self.rpo_idx(b)?;
        (self.idom[i] != i).then(|| self.order[self.idom[i]])
    }

    /// Natural-loop nesting depth per reachable block (0 = outside all
    /// loops, 1 = a top-level loop body). An edge `b -> s` with `s`
    /// dominating `b` is a back edge; a loop's body is `header` plus the
    /// backward predecessor walk from its latches, latches grouped by
    /// header so a multi-latch loop counts once. Profitability input
    /// only (sroa's movewhole frequency weighting): irreducible overlap
    /// can overcount a depth — never a correctness input. The backward
    /// walks are edge-scan bounded at 64x the block count; past the
    /// budget the loops found so far stand (a tracing note names the
    /// function at the caller).
    pub fn loop_depths(&self, ctx: &Context, st: &State) -> FxHashMap<Ptr<BasicBlock>, u32> {
        let mut depth: FxHashMap<Ptr<BasicBlock>, u32> = FxHashMap::default();
        let mut preds: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
        let mut latches: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
        let mut budget = 64 * self.order.len() + 64;
        let mut sv: Vec<Ptr<BasicBlock>> = Vec::new();
        'edges: for &b in &self.order {
            sv.clear();
            succs_into(ctx, st, b, &mut sv);
            for &s in &sv {
                if budget == 0 {
                    break 'edges;
                }
                budget -= 1;
                if self.contains(s) {
                    preds.entry(s).or_default().push(b);
                    if self.dominates(s, b) {
                        latches.entry(s).or_default().push(b);
                    }
                }
            }
        }
        if budget == 0 {
            return depth;
        }
        'loops: for (header, ls) in &latches {
            let mut body: rustc_hash::FxHashSet<Ptr<BasicBlock>> =
                [*header].into_iter().collect();
            let mut stack: Vec<Ptr<BasicBlock>> =
                ls.iter().copied().filter(|&l| l != *header).collect();
            for &l in &stack {
                body.insert(l);
            }
            while let Some(n) = stack.pop() {
                if let Some(ps) = preds.get(&n) {
                    for i in 0..ps.len() {
                        if budget == 0 {
                            break 'loops;
                        }
                        budget -= 1;
                        let p = ps[i];
                        if self.contains(p) && body.insert(p) {
                            stack.push(p);
                        }
                    }
                }
            }
            for m in body {
                *depth.entry(m).or_insert(0) += 1;
            }
        }
        depth
    }
}

/// `a` strictly dominates `b` — same block settled by op order, others
/// by the domtree built lazily in `slot` for function `f`.
pub fn op_dominates(
    ctx: &Context,
    st: &State,
    slot: &mut Option<Dom>,
    f: Ptr<Operation>,
    a: Ptr<Operation>,
    b: Ptr<Operation>,
) -> bool {
    if a == b {
        return false;
    }
    let (Some(ab), Some(bb)) = (
        a.deref(ctx).get_parent_block(),
        b.deref(ctx).get_parent_block(),
    ) else {
        return false;
    };
    if ab == bb {
        let mut cur = a.get_next(ctx);
        while let Some(op) = cur {
            if op == b {
                return true;
            }
            cur = op.get_next(ctx);
        }
        return false;
    }
    if slot.is_none() {
        *slot = Dom::new(ctx, st, f);
    }
    slot.as_ref().is_some_and(|d| d.dominates(ab, bb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline::{blocks, ops};
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::{CallOp, FuncOp};

    /// An invoke is `call; br then` with its pad in `st.invokes` keyed by
    /// the *call*. With only the terminator looked up, the pad and the
    /// cleanup behind it were unreachable, and sroa-fwd forwarded a store
    /// the unwind path bypasses into a load there (scraper in nushell's
    /// build: "uses value from non-dominating block" after lowering).
    #[test]
    fn invoke_pad_is_reachable() {
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @callee: llvm.func <llvm.void () variadic = false> [] {
          ^e():
            llvm.return
          };
          llvm.func @f: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            c = llvm.call @callee () : llvm.func <llvm.void () variadic = false>;
            llvm.br ^next()
          ^next():
            llvm.return
          ^pad():
            llvm.return
          }
        }
        "#;
        let ctx = &mut Context::new();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .last()
            .unwrap();
        let bs = blocks(ctx, f);
        let (entry, pad) = (bs[0], bs[2]);
        let call = ops(ctx, entry)
            .into_iter()
            .find(|&o| Operation::is_op::<CallOp>(o, ctx))
            .unwrap();
        let mut st = State::default();
        st.invokes.insert(ctx, call, (pad, false));
        let dom = Dom::new(ctx, &st, f).unwrap();
        assert!(dom.contains(pad), "landing pad of a non-terminator invoke is unreachable");
        assert!(dom.dominates(entry, pad));
    }
}

#[cfg(test)]
mod looptests {
    use super::*;
    use crate::inline::{blocks, ops};
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;

    fn dom_of(ctx: &mut Context, st: &State, input: &str) -> (Dom, Ptr<Operation>) {
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        (Dom::new(ctx, st, f).unwrap(), f)
    }

    /// Natural-loop nesting depth: a nested pair (inner body depth 2,
    /// outer-only blocks depth 1), a two-latch loop (counts once) and
    /// code outside loops.
    #[test]
    fn loop_nesting_depths() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^entry(c: builtin.integer i1):
            llvm.br ^h1()
          ^h1():
            llvm.cond_br if c ^pre() else ^x1()
          ^pre():
            llvm.br ^h2()
          ^h2():
            llvm.cond_br if c ^b2() else ^x2()
          ^b2():
            llvm.br ^h2()
          ^x2():
            llvm.br ^h1()
          ^x1():
            llvm.cond_br if c ^h3() else ^out()
          ^h3():
            llvm.cond_br if c ^l1() else ^out()
          ^l1():
            llvm.br ^h3()
          ^out():
            llvm.return
          }
        }
        "#;
        let ctx = &mut Context::new();
        let st = State::default();
        let (dom, f) = dom_of(ctx, &st, input);
        let bs = blocks(ctx, f);
        let depth = dom.loop_depths(ctx, &st);
        let d = |i: usize| depth.get(&bs[i]).copied().unwrap_or(0);
        assert_eq!(d(0), 0, "entry outside loops");
        assert_eq!(d(1), 1, "h1 outer header");
        assert_eq!(d(2), 1, "pre inner preheader, outer body only");
        assert_eq!(d(3), 2, "h2 nested header");
        assert_eq!(d(4), 2, "b2 inner latch");
        assert_eq!(d(5), 1, "x2 outer latch, outside inner");
        assert_eq!(d(6), 0, "x1 past the outer loop");
        assert_eq!(d(7), 1, "h3 two-latch loop header counts once");
        assert_eq!(d(8), 1, "l1 second latch of the same loop");
        assert_eq!(d(9), 0, "out");
    }

}
