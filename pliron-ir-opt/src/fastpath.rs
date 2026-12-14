//! Fast-path partial inlining (`PLIRON_FASTPATH=1|2|3`, opt-in): the part
//! of a callee that runs before it does anything, cloned in front of a call
//! the inliner kept.
//!
//! ```text
//! fn string(input) -> Result<Cursor, Reject> {
//!     if input.starts_with("\"") { cooked_string(..) }      // big
//!     else if input.starts_with("r") { raw_string(..) }     // big
//!     else { Err(Reject) }
//! }
//! ```
//!
//! proc-macro2's lexer tries `string`, `byte_string`, `float` and `int` on
//! every token, and each says no nearly every time. Each is too big to
//! inline, so the answer cost a call, six pushes, a frame and the pops
//! (LLVM has them all inside one 9.9 KB `literal`; pasting them together
//! whole costs us more than it saves, see
//! `docs/history/2026-12-14-wave4-specref.md`, "Wave 6").
//!
//! The *fast-path region* of a callee is the set of blocks that
//!
//! * are reached from the entry through blocks of the set alone,
//! * hold nothing but ops that write no memory outside the callee's own
//!   frame (pure ops, loads, allocas, stores and `memcpy`s into those
//!   allocas, also when the address reaches them as the block parameter
//!   an inlined callee's result slot is, lifetime markers,
//!   `memcmp`/`bcmp`), and
//! * can reach a `return` through the set, on a path that enters no block
//!   twice.
//!
//! [`crate::inline::inline_prefix`] clones the region in front of the call.
//! A clone that reaches a `return` has computed what the call would have
//! returned, having written nothing anyone can see: the call is skipped. A
//! clone that leaves the region jumps to the original call, which starts
//! over; what the clones did up to there is the callee's own first steps,
//! done twice, in slots of their own. An edge that would close a cycle
//! leaves the region too, so the clone of a loop is its first iteration.
//! So the rewrite is exact whatever the region is, and choosing regions
//! and sites is a question of cost only.
//!
//! Regions. A region is taken whole or not at all: one cut short does the
//! callee's first steps and then calls it anyway, on the paths that were
//! worth copying (`string`'s whole region saves 15M instructions in syn's
//! lexer; its cheapest path to a `return` alone saves none). Its size is
//! counted without what the passes behind this one remove (slots and their
//! traffic, markers, address arithmetic: [`weight`]) and bounded by
//! `PLIRON_FASTPATH_OPS` ([`OPS`]). Callees under `PLIRON_FASTPATH_MIN` ops
//! (300) are the inliner's business, and a callee's region is cloned at
//! most `PLIRON_FASTPATH_SITES` times (2) in one CGU.
//!
//! Sites. A call whose region returns saves the call and the callee's
//! frame; one that leaves the region pays for the region twice, and the
//! caller carries the clone either way. Which happens is not in the code,
//! so the mode picks the shape where it is likely:
//!
//! * `=1`: an *alternation*, `a(x)` else `b(x)` else `c(x)`, of which at
//!   most one succeeds: two sites of one caller that take the same
//!   argument, one reached from the other without going round a loop
//!   ([`alternation`]).
//! * `=2`: any caller with two sites. Also takes the arms of a `match` in
//!   a loop that each call a helper (regex-automata's `search_imp` and its
//!   look-behind tests: regex_search +6%).
//! * `=3`: every site (miniz_oxide's `compress_inner`: flate2 +12%).
//!
//! `PLIRON_FASTPATH_X64` is the same knob read on x86-64 only, when
//! `PLIRON_FASTPATH` is unset: the target records where a value was
//! measured, not a property of the architecture.
//! `PLIRON_FASTPATH_FNS=<substr>,..` (measurement probe) keeps only callees
//! whose symbol contains one of the substrings.
//!
//! Runs inside `partinline::run` (after the inliner, callees before
//! callers, so a region may hold the clones a callee took itself), and so
//! not at all under `PLIRON_PARTINLINE=0`. Linear: one walk per callee for
//! its region (back from its `return`s, at most [`MAX_WALK`] blocks), one
//! scan over call sites; [`alternation`] has its own caps.
//! `PLIRON_TRACE=pliron::fastpath=debug` prints regions and sites,
//! `PLIRON_REMARKS` the callees without a region and the sites refused.

use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::context::{Context, Ptr};
use pliron::irbuild::listener::DummyListener;
use pliron::irbuild::rewriter::IRRewriter;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::op_cast;
use pliron::operation::Operation;
use pliron::value::Value;
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::cleanup::Pure;
use crate::inline::{blocks, direct_callee, ops, ops_iter};
use crate::nowrite::PURE;
use crate::state::State;

/// Blocks of one callee looked at for its region (a callee past it has
/// none).
const MAX_WALK: usize = 4096;
/// Default of `PLIRON_FASTPATH_OPS`: [`weight`]ed ops in a region.
/// proc-macro2's four literal scanners need 72, 291, 347 and 817.
const OPS: usize = 1000;
/// libc functions that only read memory.
const READERS: &[&str] = &["memcmp", "bcmp"];

thread_local! {
    static TEST_MODE: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_FASTPATH` on the current thread for `f` (tests).
pub fn with_mode_for_test<T>(mode: u8, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<u8>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_MODE.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_MODE.with(|c| c.replace(Some(mode))));
    f()
}

fn mode(st: &State) -> u8 {
    TEST_MODE.with(|c| c.get()).unwrap_or_else(|| {
        crate::env_get("PLIRON_FASTPATH")
            .or_else(|| if st.target.is_x64() { crate::env_get("PLIRON_FASTPATH_X64") } else { None })
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    })
}

fn knob(name: &str, default: usize) -> usize {
    crate::env_get(name).and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// A callee's fast-path region.
pub struct Region {
    /// In the callee's block order, the entry first.
    pub blocks: Vec<Ptr<BasicBlock>>,
    /// Edges between two blocks of the region that the clones must not
    /// follow (block, successor index): the ones that close a cycle.
    pub cut: Vec<(Ptr<BasicBlock>, usize)>,
    /// Ops in `blocks`.
    pub ops: usize,
    /// The same by [`weight`]: what `PLIRON_FASTPATH_OPS` bounds.
    pub lean: usize,
    /// Edges that leave the region: to the rest of the callee, and `cut`.
    pub exits: usize,
}

/// Block parameters followed, and edges into one block looked at, to find
/// the slot a pointer names.
const FRAME_DEPTH: usize = 4;
const FRAME_EDGES: usize = 8;

/// An address into the function's own frame: an alloca through any `gep`
/// chain, or a block parameter that every edge into its block gives such an
/// address (the result slot of an inlined callee: the inliner passes the
/// call's arguments to the clone's entry block). What is stored there dies
/// with the frame.
fn frame_local(ctx: &Context, mut p: Value, depth: usize) -> bool {
    loop {
        match p.defining_op() {
            Some(d) if Operation::is_op::<AllocaOp>(d, ctx) => return true,
            Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => p = d.deref(ctx).get_operand(ctx, 0),
            Some(_) => return false,
            None => {
                let (Some(b), Ok(i)) = (p.get_defining_block(ctx), p.try_find_index(ctx)) else {
                    return false;
                };
                // A parameter of the function is the caller's memory.
                let entry = b.deref(ctx).get_parent_region().and_then(|r| r.deref(ctx).get_head());
                if depth == 0 || entry == Some(b) {
                    return false;
                }
                let na = b.deref(ctx).get_num_arguments();
                let (mut edges, mut found) = (0usize, false);
                for u in b.uses_iter(ctx) {
                    edges += 1;
                    if edges > FRAME_EDGES {
                        return false;
                    }
                    let o = Operation::get_op_dyn(u.user_op(), ctx);
                    let Some(args) =
                        op_cast::<dyn BranchOpInterface>(&*o).map(|br| br.successor_operands(ctx, u.find_index(ctx)))
                    else {
                        return false;
                    };
                    if args.len() != na {
                        return false;
                    }
                    // A loop passing the parameter back to itself adds
                    // nothing.
                    if args[i] == p {
                        continue;
                    }
                    if !frame_local(ctx, args[i], depth - 1) {
                        return false;
                    }
                    found = true;
                }
                return found;
            }
        }
    }
}

/// What an op of a region costs once the clone has been through the
/// passes behind this one: the slots an unoptimized body keeps its values
/// in, their markers and the address arithmetic are gone by then
/// (`string`'s region is 285 ops, 60 of them left by this count).
fn weight(ctx: &Context, st: &State, op: Ptr<Operation>) -> usize {
    let o = op.deref(ctx);
    macro_rules! is {
        ($t:ty) => {
            Operation::is_op::<$t>(op, ctx)
        };
    }
    if is!(LoadOp) {
        return !frame_local(ctx, o.get_operand(ctx, 0), FRAME_DEPTH) as usize;
    }
    if is!(CallOp) {
        return 4;
    }
    if is!(CallIntrinsicOp) {
        return !st.intrinsics.get(op).is_some_and(|n| n.starts_with("llvm.lifetime.") || n.starts_with("llvm.assume"))
            as usize;
    }
    let free = is!(AllocaOp)
        || is!(StoreOp)
        || is!(ConstantOp)
        || is!(UndefOp)
        || is!(PoisonOp)
        || is!(ZeroOp)
        || is!(GetElementPtrOp)
        || is!(BrOp)
        || is!(ExtractValueOp)
        || is!(InsertValueOp)
        || is!(BitcastOp)
        || is!(TruncOp)
        || is!(ZExtOp)
        || is!(ReturnOp);
    !free as usize
}

/// An op a region may hold: it writes nothing outside the callee's frame,
/// does not synchronize, and can be run twice.
fn op_ok(ctx: &Context, st: &State, pure: &Pure, op: Ptr<Operation>) -> bool {
    let o = op.deref(ctx);
    if o.num_regions() != 0 || st.volatile.contains(op) || st.rmw.contains(op) {
        return false;
    }
    if pure.erasable(ctx, st, op) {
        return true;
    }
    macro_rules! is {
        ($t:ty) => {
            Operation::is_op::<$t>(op, ctx)
        };
    }
    if is!(ConstantOp) || is!(UndefOp) || is!(PoisonOp) || is!(ZeroOp) {
        return true;
    }
    if is!(AllocaOp) {
        // A static slot (the inliner's clones keep theirs out of the entry
        // block the same way).
        return o.get_num_results() == 1 && st.allocas.contains(o.get_result(ctx, 0));
    }
    if is!(StoreOp) {
        return frame_local(ctx, o.get_operand(ctx, 1), FRAME_DEPTH);
    }
    if is!(CallIntrinsicOp) {
        return st.intrinsics.get(op).is_some_and(|n| {
            PURE.iter().any(|p| n.starts_with(p))
                || (matches!(n.as_str(), "llvm.memcpy" | "llvm.memmove" | "llvm.memset")
                    && o.get_num_operands() >= 1
                    && frame_local(ctx, o.get_operand(ctx, 0), FRAME_DEPTH))
        });
    }
    if is!(CallOp) {
        return !st.invokes.contains(op)
            && st.calls.get(op).is_some_and(|c| !c.tail)
            && direct_callee(ctx, st, op).is_some_and(|c| READERS.contains(&c.as_str()));
    }
    false
}

/// `b`'s successors when every op of `b` may be in a region.
fn block_ok(ctx: &Context, st: &State, pure: &Pure, b: Ptr<BasicBlock>) -> Option<Vec<Ptr<BasicBlock>>> {
    let os = ops(ctx, b);
    let (&t, rest) = os.split_last()?;
    if !(Operation::is_op::<BrOp>(t, ctx)
        || Operation::is_op::<CondBrOp>(t, ctx)
        || Operation::is_op::<SwitchOp>(t, ctx)
        || Operation::is_op::<ReturnOp>(t, ctx))
        || st.invokes.contains(t)
    {
        return None;
    }
    if !rest.iter().all(|&o| op_ok(ctx, st, pure, o)) {
        return None;
    }
    Some(t.deref(ctx).successors(ctx).collect())
}

/// The fast-path region of `f`, or why it has none.
pub fn region_of(
    ctx: &Context,
    st: &State,
    pure: &Pure,
    f: Ptr<Operation>,
    max_ops: usize,
) -> Result<Region, &'static str> {
    let all = blocks(ctx, f);
    let Some(&entry) = all.first() else {
        return Err("no body");
    };
    // Blocks of allowed ops that reach a `return` through such blocks,
    // each with its successors and its size: a walk back from the
    // `return`s. (Forward from the entry it would take in every block up
    // to the first call on each path, most of which lead nowhere.)
    if block_ok(ctx, st, pure, entry).is_none() {
        return Err("entry has effects");
    }
    let mut ok: FxHashMap<Ptr<BasicBlock>, (Vec<Ptr<BasicBlock>>, usize)> = FxHashMap::default();
    let mut bad: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut work: Vec<Ptr<BasicBlock>> = all
        .iter()
        .copied()
        .filter(|b| b.deref(ctx).get_tail().is_some_and(|t| Operation::is_op::<ReturnOp>(t, ctx)))
        .collect();
    while let Some(b) = work.pop() {
        if ok.contains_key(&b) || bad.contains(&b) {
            continue;
        }
        if ok.len() >= MAX_WALK {
            return Err("too many blocks without effects");
        }
        match block_ok(ctx, st, pure, b) {
            Some(s) => {
                ok.insert(b, (s, ops_iter(ctx, b).map(|o| weight(ctx, st, o)).sum()));
                work.extend(b.uses_iter(ctx).filter_map(|u| u.user_op().deref(ctx).get_parent_block()));
            }
            None => {
                bad.insert(b);
            }
        }
    }
    if !ok.contains_key(&entry) {
        return Err("no return without effects");
    }
    // One depth-first walk: `post` lists a block after its successors, and
    // an edge to a block still on the stack closes a cycle. Such an edge
    // leaves the region (the clone of a loop is its first iteration).
    let mut post: Vec<Ptr<BasicBlock>> = Vec::with_capacity(ok.len());
    let mut back: FxHashSet<(Ptr<BasicBlock>, usize)> = FxHashSet::default();
    let mut state: FxHashMap<Ptr<BasicBlock>, u8> = FxHashMap::default();
    let mut stack: Vec<(Ptr<BasicBlock>, usize)> = vec![(entry, 0)];
    state.insert(entry, 1);
    while let Some((b, i)) = stack.last_mut() {
        let succs = &ok[b].0;
        if *i < succs.len() {
            let (at, s) = (*i, succs[*i]);
            *i += 1;
            if !ok.contains_key(&s) {
                continue;
            }
            match state.get(&s) {
                None => {
                    state.insert(s, 1);
                    stack.push((s, 0));
                }
                Some(1) => {
                    back.insert((*b, at));
                }
                _ => {}
            }
        } else {
            state.insert(*b, 2);
            post.push(*b);
            stack.pop();
        }
    }
    // The edges of the region's graph: between walked blocks, not closing
    // a cycle.
    let fwd = |b: Ptr<BasicBlock>| {
        let back = &back;
        let ok = &ok;
        ok[&b]
            .0
            .iter()
            .enumerate()
            .filter(move |&(i, s)| ok.contains_key(s) && !back.contains(&(b, i)))
            .map(|(_, &s)| s)
    };
    // The blocks a `return` is reachable from.
    let mut good: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    for &b in &post {
        let ret = b
            .deref(ctx)
            .get_tail()
            .is_some_and(|t| Operation::is_op::<ReturnOp>(t, ctx));
        if ret || fwd(b).any(|s| good.contains(&s)) {
            good.insert(b);
        }
    }
    if !good.contains(&entry) {
        return Err("no return without effects");
    }
    // All of it or nothing: a region cut short does the callee's first
    // steps and then calls it anyway, on the very paths that were worth
    // copying (measured: `string`'s whole region saves 15M instructions
    // in syn's lexer, its cheapest path to a `return` alone saves none).
    let lean: usize = good.iter().map(|b| ok[b].1).sum();
    if lean > max_ops {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::fastpath", "region of {lean} ops, {} blocks: over {max_ops}", good.len());
        }
        return Err("region too big");
    }
    let region: Vec<Ptr<BasicBlock>> = all.iter().copied().filter(|b| good.contains(b)).collect();
    let mut nops = 0usize;
    let mut exits = 0usize;
    let mut cut: Vec<(Ptr<BasicBlock>, usize)> = Vec::new();
    let inside: FxHashSet<Ptr<BasicBlock>> = all.iter().copied().collect();
    for &b in &region {
        for (i, s) in ok[&b].0.iter().enumerate() {
            if !good.contains(s) {
                exits += 1;
            } else if back.contains(&(b, i)) {
                exits += 1;
                cut.push((b, i));
            }
        }
        for op in ops(ctx, b) {
            nops += 1;
            // Every value a clone reads must be a clone, a parameter or a
            // definition outside the function. Dominance gives this for a
            // set that holds a path from the entry to each of its blocks;
            // check it anyway.
            for v in op.deref(ctx).operands(ctx) {
                if let Some(db) = v.get_defining_block(ctx)
                    && inside.contains(&db)
                    && !good.contains(&db)
                {
                    return Err("reads a value defined outside the region");
                }
            }
        }
    }
    if exits == 0 {
        return Err("the whole body is the region");
    }
    Ok(Region {
        blocks: region,
        cut,
        ops: nops,
        lean,
        exits,
    })
}

/// Callees before callers (a post-order of the direct-call graph).
fn bottom_up(ctx: &Context, st: &State, fns: &[(String, Ptr<Operation>)]) -> Vec<usize> {
    let idx_of: FxHashMap<&str, usize> = fns.iter().enumerate().map(|(i, (s, _))| (s.as_str(), i)).collect();
    let mut callees: Vec<Vec<usize>> = Vec::with_capacity(fns.len());
    for (i, (_, f)) in fns.iter().enumerate() {
        let mut cs: Vec<usize> = Vec::new();
        for b in blocks(ctx, *f) {
            for op in ops(ctx, b) {
                if let Some(c) = direct_callee(ctx, st, op)
                    && let Some(&ci) = idx_of.get(c.as_str())
                    && ci != i
                    && !cs.contains(&ci)
                {
                    cs.push(ci);
                }
            }
        }
        callees.push(cs);
    }
    let mut state = vec![0u8; fns.len()];
    let mut order = Vec::with_capacity(fns.len());
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in 0..fns.len() {
        if state[root] != 0 {
            continue;
        }
        state[root] = 1;
        stack.push((root, 0));
        while let Some((u, pos)) = stack.last_mut() {
            if *pos < callees[*u].len() {
                let v = callees[*u][*pos];
                *pos += 1;
                if state[v] == 0 {
                    state[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                order.push(*u);
                state[*u] = 2;
                stack.pop();
            }
        }
    }
    order
}

/// Sites looked at for [`alternation`] in one caller, and the size of a
/// caller it gives up on.
const ALT_SITES: usize = 16;
const ALT_WALK: usize = 4096;

/// What a call argument is, for "the same input": the value, or for a
/// load the address it reads (the two halves of a slice passed again are
/// loaded again from the slot that holds it).
fn arg_keys(ctx: &Context, st: &State, call: Ptr<Operation>) -> Vec<(bool, Value)> {
    let o = call.deref(ctx);
    (0..o.get_num_operands())
        .map(|i| o.get_operand(ctx, i))
        .filter(|v| !st.consts.contains(*v))
        .map(|v| match v.defining_op() {
            Some(d) if Operation::is_op::<LoadOp>(d, ctx) => (true, d.deref(ctx).get_operand(ctx, 0)),
            _ => (false, v),
        })
        .collect()
}

/// `PLIRON_FASTPATH=1`: the sites of `sites` (the caller `f`'s, in block
/// order) that are part of an alternation: another site takes an argument
/// this one takes, and one of the two is reached from the other without
/// going round a loop. `a(x)` else `b(x)` else `c(x)` is one; the arms of
/// a `match` inside a loop, each calling another helper, are not (one runs
/// per iteration), nor is drop glue calling the glue of one field after
/// another.
fn alternation(ctx: &Context, st: &State, f: Ptr<Operation>, sites: &[(Ptr<Operation>, String)]) -> Vec<bool> {
    let n = sites.len().min(ALT_SITES);
    let mut keep = vec![false; sites.len()];
    if n < 2 {
        return keep;
    }
    let keys: Vec<Vec<(bool, Value)>> = sites[..n].iter().map(|(c, _)| arg_keys(ctx, st, *c)).collect();
    let block: Vec<Ptr<BasicBlock>> = sites[..n].iter().map(|(c, _)| c.deref(ctx).get_parent_block().unwrap()).collect();
    let shares = |i: usize, j: usize| keys[i].iter().any(|k| keys[j].contains(k));
    if !(0..n).any(|i| (0..n).any(|j| j != i && shares(i, j))) {
        return keep;
    }
    // The edges that close a loop: to a block still on the stack of a
    // depth-first walk from the entry.
    let succs = |b: Ptr<BasicBlock>| -> Vec<Ptr<BasicBlock>> {
        b.deref(ctx).get_tail().map(|t| t.deref(ctx).successors(ctx).collect()).unwrap_or_default()
    };
    let mut back: FxHashSet<(Ptr<BasicBlock>, Ptr<BasicBlock>)> = FxHashSet::default();
    let Some(&entry) = blocks(ctx, f).first() else {
        return keep;
    };
    let mut state: FxHashMap<Ptr<BasicBlock>, bool> = FxHashMap::default();
    let mut stack: Vec<(Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>, usize)> = vec![(entry, succs(entry), 0)];
    state.insert(entry, true);
    while let Some((b, ss, i)) = stack.last_mut() {
        if *i < ss.len() {
            let s = ss[*i];
            *i += 1;
            match state.get(&s) {
                None => {
                    if state.len() >= ALT_WALK {
                        return keep;
                    }
                    state.insert(s, true);
                    stack.push((s, succs(s), 0));
                }
                Some(true) => {
                    back.insert((*b, s));
                }
                Some(false) => {}
            }
        } else {
            state.insert(*b, false);
            stack.pop();
        }
    }
    for i in 0..n {
        let with: Vec<usize> = (0..n).filter(|&j| j != i && !(keep[i] && keep[j]) && shares(i, j)).collect();
        if with.is_empty() {
            continue;
        }
        // The blocks reached from site `i`'s over the other edges.
        let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        let mut work = vec![block[i]];
        while let Some(b) = work.pop() {
            for s in succs(b) {
                if !back.contains(&(b, s)) && seen.insert(s) {
                    work.push(s);
                }
            }
        }
        for j in with {
            // Later in the same block, or in a block reached.
            if (block[j] == block[i] && j > i) || seen.contains(&block[j]) {
                keep[i] = true;
                keep[j] = true;
            }
        }
    }
    keep
}

/// The clones need no lifetime markers (a slot without any is live for the
/// whole function, which is always right; a clone's slots are clones, so
/// no marker of the caller's own slots is among them), and the callee's
/// slots that only its slow part uses are dead in the caller. `new` is
/// what `inline_prefix` made, never the caller's own blocks.
fn tidy(ctx: &mut Context, st: &mut State, new: &[Ptr<BasicBlock>]) {
    let mut allocas: Vec<Ptr<Operation>> = Vec::new();
    for &b in new {
        for op in ops(ctx, b) {
            if st.intrinsics.get(op).is_some_and(|n| n.starts_with("llvm.lifetime.")) {
                st.intrinsics.remove(op);
                Operation::erase(op, ctx);
            } else if Operation::is_op::<AllocaOp>(op, ctx) {
                allocas.push(op);
            }
        }
    }
    for op in allocas {
        let v = op.deref(ctx).get_result(ctx, 0);
        if !v.is_used(ctx) {
            st.allocas.remove(v);
            st.lt_slices.remove(v);
            Operation::erase(op, ctx);
        }
    }
}

/// Clone fast-path regions in front of the calls that qualify. Returns
/// the number of call sites rewritten.
pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    let mode = mode(st);
    if mode == 0 {
        return 0;
    }
    let max_ops = knob("PLIRON_FASTPATH_OPS", OPS);
    let min_callee = knob("PLIRON_FASTPATH_MIN", 300);
    let max_sites = knob("PLIRON_FASTPATH_SITES", 2);
    // Measurement probe: only callees whose symbol contains one of these.
    let only: Vec<String> = crate::env_get("PLIRON_FASTPATH_FNS")
        .map(|s| s.split(',').map(str::to_string).collect())
        .unwrap_or_default();
    let tron = pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::fastpath", tracing::Level::DEBUG);
    let fns: Vec<(String, Ptr<Operation>)> = st
        .funcs
        .iter()
        .filter(|(_, fi)| crate::opt_body(ctx, st, fi.op))
        .map(|(s, fi)| (s.clone(), fi.op))
        .collect();
    let order = bottom_up(ctx, st, &fns);
    let pure = Pure::new();
    // A callee's region, computed when the first site asks; dropped when
    // the callee's own body is rewritten.
    let mut regions: FxHashMap<String, Option<std::rc::Rc<Region>>> = FxHashMap::default();
    let mut taken: FxHashMap<String, usize> = FxHashMap::default();
    let mut rw = IRRewriter::<DummyListener>::default();
    let mut n = 0usize;
    for idx in order {
        let (ref caller, f) = fns[idx];
        let mut sites: Vec<(Ptr<Operation>, String)> = Vec::new();
        let mut doomed: Option<FxHashSet<Ptr<BasicBlock>>> = None;
        for b in blocks(ctx, f) {
            for op in ops(ctx, b) {
                // A call with a landing pad qualifies: it keeps its pad
                // where it goes (as `devirt`'s fallback call does), and no
                // op of a region unwinds.
                if !Operation::is_op::<CallOp>(op, ctx) {
                    continue;
                }
                let Some(cs) = direct_callee(ctx, st, op) else {
                    continue;
                };
                if cs == caller || !(only.is_empty() || only.iter().any(|o| cs.contains(o.as_str()))) {
                    continue;
                }
                let Some(fi) = st.funcs.get(cs) else {
                    continue;
                };
                if fi.no_inline
                    || fi.cold
                    || fi.always_inline
                    || !crate::opt_body(ctx, st, fi.op)
                    || !st.calls.get(op).is_some_and(|c| !c.tail && c.fn_ty == fi.ty)
                {
                    continue;
                }
                if doomed
                    .get_or_insert_with(|| crate::inline::doomed_blocks(ctx, st, f))
                    .contains(&b)
                {
                    continue;
                }
                let reg = regions.entry(cs.clone()).or_insert_with(|| {
                    let size: usize = blocks(ctx, fi.op).into_iter().map(|b| ops(ctx, b).len()).sum();
                    let r = if size < min_callee {
                        Err("callee is small")
                    } else {
                        region_of(ctx, st, &pure, fi.op, max_ops)
                    };
                    match r {
                        Ok(r) => {
                            if tron {
                                tracing::debug!(target: "pliron::fastpath", "region {cs}: {} blocks, {} ops ({} lean), {} exits ({} cut), callee {size} ops", r.blocks.len(), r.ops, r.lean, r.exits, r.cut.len());
                            }
                            Some(std::rc::Rc::new(r))
                        }
                        Err(why) => {
                            if size >= min_callee {
                                pliron_cfg::remark!("fastpath", caller, cs; "no region ({why}) n={size}");
                            }
                            None
                        }
                    }
                });
                if reg.is_some() {
                    sites.push((op, cs.clone()));
                }
            }
        }
        if sites.is_empty() {
            continue;
        }
        if mode == 2 && sites.len() < 2 {
            pliron_cfg::remark!("fastpath", caller, &sites[0].1; "the caller's one site");
            continue;
        }
        if mode == 1 {
            let keep = alternation(ctx, st, f, &sites);
            let mut i = 0;
            sites.retain(|(_, cs)| {
                i += 1;
                if !keep[i - 1] {
                    pliron_cfg::remark!("fastpath", caller, cs; "not tried after another on the same input");
                }
                keep[i - 1]
            });
        }
        let mut changed = false;
        for (call, cs) in sites {
            let t = taken.entry(cs.clone()).or_default();
            if *t >= max_sites {
                pliron_cfg::remark!("fastpath", caller, &cs; "region cloned {max_sites} times already");
                continue;
            }
            let Some(reg) = regions.get(&cs).cloned().flatten() else {
                continue;
            };
            let callee = st.funcs.get(&cs).unwrap().op;
            let new = crate::inline::inline_prefix(ctx, st, &mut rw, call, callee, &cs, caller, &reg.blocks, &reg.cut);
            tidy(ctx, st, &new);
            *t += 1;
            n += 1;
            changed = true;
            if tron {
                tracing::debug!(target: "pliron::fastpath", "site {caller} <- {cs}: {} ops", reg.lean);
            }
        }
        if changed {
            regions.remove(caller.as_str());
        }
    }
    if tron && n > 0 {
        tracing::debug!(target: "pliron::fastpath", "{}: {n} sites", st.cgu);
    }
    n
}
