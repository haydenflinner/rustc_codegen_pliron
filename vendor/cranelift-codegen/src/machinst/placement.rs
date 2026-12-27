//! PLIRON: chain-based block placement with static branch probabilities
//! (`PLIRON_PLACE=1`), in the style of LLVM's MachineBlockPlacement.
//!
//! Runs at emission on the VCode CFG, after register allocation, and only
//! chooses the order blocks are emitted in: `MachBuffer::optimize_branches`
//! then turns adjacency into fallthrough. Lowering and regalloc see the
//! RPO-based `BlockLoweringOrder` as before; cold blocks still go last.
//!
//! 1. Edge probabilities (Ball-Larus-lite): a cold target is unlikely, a
//!    back edge is likely, a loop exit is unlikely, otherwise even.
//! 2. Block frequencies by packaged loops (BlockFrequencyInfo): a loop's
//!    body is distributed relative to its header once, scaled by
//!    `1 / (1 - back-edge mass)`, capped, and packaged into its parent.
//! 3. Chains: per loop, innermost first, a greedy walk from the header
//!    takes the hottest unplaced successor (unless a hotter predecessor
//!    of that successor is still unplaced); loop chains are rotated to
//!    the layout with the fewest expected taken branches; the function
//!    chain is built from the entry the same way, with loop chains as
//!    units.
//!
//! Bails (keeps the incoming order) on irreducible or oversized CFGs.

use alloc::vec;
use alloc::vec::Vec;

/// Probability weights (out of their row's sum).
const W_EVEN: f64 = 32.0;
const W_COLD: f64 = 1.0;
const W_BACK: f64 = 124.0;
const W_NOT_BACK: f64 = 4.0;
/// A CLIF-hinted unlikely arm against an even sibling (~11%).
const W_UNLIKELY: f64 = 4.0;
/// PLIRON (`PLIRON_PLACE_EQPROB`, default on, `=0` off): an unhinted
/// `var1 == var2` (`>= 16`-bit non-constant integer) arm against its
/// inequality continuation (~15.8% vs 84.2%), applied only when neither
/// arm is cold, a back-edge, explicitly hinted, or a loop exit.
const W_EQ_VAR: f64 = 6.0;
/// Loop scale cap (LLVM caps at 2^12 per loop; nested loops multiply).
const SCALE_CAP: f64 = 4096.0;
const FREQ_CAP: f64 = 1.0e12;
/// A conditional branch instruction that is not taken still costs this
/// fraction of a taken one (fetch slot). Breaks the tie between
/// `H: b.!c exit; B: ...; b H` (two branch instructions per iteration)
/// and `B: ...; H: b.c B` (one) in favor of the latter.
const COND_INST_COST: f64 = 0.2;
const MAX_BLOCKS: usize = 20_000;
const MAX_LOOP_WALK: usize = 400_000;
const MAX_ROTATE: usize = 64;

/// Total order on f64 for the heap (NaN never occurs).
#[derive(PartialEq, PartialOrd)]
struct OrdF(f64);
impl Eq for OrdF {}
impl Ord for OrdF {
    fn cmp(&self, o: &Self) -> core::cmp::Ordering {
        self.partial_cmp(o).unwrap_or(core::cmp::Ordering::Equal)
    }
}

struct Loop {
    header: usize,
    /// Blocks whose innermost loop is this one.
    members: Vec<usize>,
    parent: Option<usize>,
    /// Sub-loops (innermost-first order is by ascending `size`).
    size: usize,
    /// Relative mass leaving the loop: (target, mass per unit header mass,
    /// already scaled).
    exits: Vec<(usize, f64)>,
    scale: f64,
    /// Entry mass relative to the parent's header.
    entry: f64,
    factor: f64,
}

/// What `analyze` computes: the loop forest, edge probabilities and block
/// frequencies that both placement and (through `frequencies`) the
/// register allocator's spill weights use.
struct Freq {
    n: usize,
    preds: Vec<Vec<usize>>,
    rpo: Vec<usize>,
    rpo_idx: Vec<usize>,
    loops: Vec<Loop>,
    /// Loop ids by ascending size (innermost first).
    asc: Vec<usize>,
    innermost: Vec<Option<usize>>,
    in_loop: Vec<Vec<bool>>,
    prob: Vec<Vec<f64>>,
    freq: Vec<f64>,
}

/// Block frequencies relative to the entry block (`succs`, `cold`,
/// `unlikely` as for `place`), or `None` where `place` would also give up
/// (tiny, huge or irreducible graphs, a cold entry).
pub fn frequencies(entry: usize, succs: &[Vec<usize>], cold: &[bool], unlikely: &[Vec<bool>]) -> Option<Vec<f64>> {
    analyze(entry, succs, cold, unlikely).map(|a| a.freq)
}

/// Score an emission order: the expected number of taken unconditional
/// jumps, taken conditional branches and block executions per entry of
/// the function, under `analyze`'s frequencies (measured ones inside
/// `with_counts`). `order` lists every block that is emitted; `empty[b]`
/// blocks emit nothing and are looked through. `None` where `analyze`
/// gives up. For `PLIRON_LAYOUT_STATS`.
pub fn score(
    entry: usize,
    succs: &[Vec<usize>],
    cold: &[bool],
    unlikely: &[Vec<bool>],
    empty: &[bool],
    order: &[usize],
) -> Option<(f64, f64, f64, f64, f64, f64)> {
    let a = analyze(entry, succs, cold, unlikely)?;
    let n = succs.len();
    let res = |mut b: usize| {
        for _ in 0..8 {
            if !empty[b] {
                break;
            }
            b = succs[b][0];
        }
        b
    };
    // The block emitted right after each block, empties skipped.
    let mut next = vec![usize::MAX; n];
    let mut prev: Option<usize> = None;
    for &b in order {
        if empty[b] {
            continue;
        }
        if let Some(p) = prev {
            next[p] = b;
        }
        prev = Some(b);
    }
    let (mut jumps, mut branches, mut blocks) = (0.0, 0.0, 0.0);
    // Of those, the ones that go backward in the order (loop back edges).
    let (mut back_jumps, mut back_branches) = (0.0, 0.0);
    let mut pos = vec![usize::MAX; n];
    for (i, &b) in order.iter().enumerate() {
        pos[b] = i;
    }
    // What no order can avoid: every block's mass that does not go to its
    // likeliest successor (each block has one fallthrough slot at best).
    let mut floor = 0.0;
    for b in 0..n {
        if empty[b] || a.freq[b] <= 0.0 {
            continue;
        }
        blocks += a.freq[b];
        if !succs[b].is_empty() {
            let best = a.prob[b].iter().cloned().fold(0.0, f64::max);
            floor += a.freq[b] * (1.0 - best);
        }
        for (k, &s0) in succs[b].iter().enumerate() {
            let w = a.freq[b] * a.prob[b][k];
            if res(s0) != next[b] {
                let back = pos[res(s0)] <= pos[b];
                if succs[b].len() == 1 {
                    jumps += w;
                    if back {
                        back_jumps += w;
                    }
                } else {
                    branches += w;
                    if back {
                        back_branches += w;
                    }
                }
            }
        }
        // A two-way branch neither of whose targets follows costs a
        // conditional branch and then a jump on the not-taken side; the
        // loop above counted both edges as taken branches, which is the
        // same number of redirects.
    }
    Some((jumps, branches, blocks, floor, back_jumps, back_branches))
}

std::thread_local! {
    /// PLIRON (`PLIRON_PGO_FREQ=1`): profile counts per block for the
    /// `analyze` call in progress (`with_counts`). A thread-local so the
    /// two entry points keep their signatures.
    static COUNTS: core::cell::RefCell<Vec<Option<u64>>> = const { core::cell::RefCell::new(Vec::new()) };
    /// PLIRON (`PLIRON_PLACE_EQPROB`): unhinted `var1 == var2` arms per
    /// block for the `analyze` call in progress (`with_eq_unlikely`).
    static EQ_UNLIKELY: core::cell::RefCell<Vec<Vec<bool>>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Run `f` (a `frequencies` or `place` call) with real profile counts:
/// where every successor of a block has a count, the edge probabilities
/// are the counts' shares instead of the static guesses (back edges 8:1,
/// hints, cold). A successor without a count of its own (a critical-edge
/// block) takes its single successor's. LLVM's profile gain is largely
/// this: block placement and spill weights from measured frequencies.
pub fn with_counts<R>(counts: Vec<Option<u64>>, f: impl FnOnce() -> R) -> R {
    COUNTS.with(|c| *c.borrow_mut() = counts);
    let r = f();
    COUNTS.with(|c| c.borrow_mut().clear());
    r
}

/// Run `f` (`frequencies`, `place`, or `score`) with unhinted `var1 == var2`
/// branch arm tags (`PLIRON_PLACE_EQPROB`).
pub fn with_eq_unlikely<R>(eq_unlikely: Vec<Vec<bool>>, f: impl FnOnce() -> R) -> R {
    EQ_UNLIKELY.with(|e| *e.borrow_mut() = eq_unlikely);
    let r = f();
    EQ_UNLIKELY.with(|e| e.borrow_mut().clear());
    r
}


std::thread_local! {
    /// PLIRON diagnostics: why `analyze` last gave up (`PLIRON_PLACE_DEBUG`).
    static BAIL: core::cell::RefCell<&'static str> = const { core::cell::RefCell::new("") };
}
fn bail<T>(why: &'static str) -> Option<T> {
    BAIL.with(|b| *b.borrow_mut() = why);
    None
}

fn analyze(entry: usize, succs: &[Vec<usize>], cold: &[bool], unlikely: &[Vec<bool>]) -> Option<Freq> {
    let n = succs.len();
    if n < 3 || n > MAX_BLOCKS || cold[entry] {
        return bail("a1");
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for b in 0..n {
        for &s in &succs[b] {
            preds[s].push(b);
        }
    }
    // RPO over the whole graph (DFS, iterative).
    let mut rpo = Vec::with_capacity(n);
    {
        let mut seen = vec![false; n];
        let mut stack: Vec<(usize, usize)> = vec![(entry, 0)];
        seen[entry] = true;
        while let Some(&mut (b, ref mut i)) = stack.last_mut() {
            if *i < succs[b].len() {
                let s = succs[b][*i];
                *i += 1;
                if !seen[s] {
                    seen[s] = true;
                    stack.push((s, 0));
                }
            } else {
                rpo.push(b);
                stack.pop();
            }
        }
        rpo.reverse();
    }
    let mut rpo_idx = vec![usize::MAX; n];
    for (i, &b) in rpo.iter().enumerate() {
        rpo_idx[b] = i;
    }
    // Dominators (Cooper-Harvey-Kennedy) on reachable blocks.
    let mut idom = vec![usize::MAX; n];
    idom[entry] = entry;
    let intersect = |idom: &[usize], rpo_idx: &[usize], mut a: usize, mut b: usize| {
        while a != b {
            while rpo_idx[a] > rpo_idx[b] {
                a = idom[a];
            }
            while rpo_idx[b] > rpo_idx[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    let mut rounds = 0;
    while changed {
        changed = false;
        rounds += 1;
        if rounds > 64 {
            return bail("a2");
        }
        for &b in rpo.iter().skip(1) {
            let mut new = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX { p } else { intersect(&idom, &rpo_idx, new, p) };
            }
            if new != usize::MAX && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    let dominates = |idom: &[usize], rpo_idx: &[usize], a: usize, mut b: usize| -> bool {
        loop {
            if a == b {
                return true;
            }
            if b == entry || idom[b] == usize::MAX {
                return false;
            }
            if rpo_idx[b] < rpo_idx[a] {
                return false;
            }
            b = idom[b];
        }
    };
    // Natural loops from dominance back edges; a retreating edge whose
    // target does not dominate its source makes the CFG irreducible: bail.
    let mut header_of: Vec<Option<usize>> = vec![None; n]; // header -> loop id
    let mut loops: Vec<Loop> = Vec::new();
    let mut in_loop: Vec<Vec<bool>> = Vec::new();
    let mut walk = 0usize;
    for &b in &rpo {
        for &s in &succs[b] {
            if rpo_idx[s] <= rpo_idx[b] {
                if !dominates(&idom, &rpo_idx, s, b) {
                    return bail("a3");
                }
                let id = match header_of[s] {
                    Some(id) => id,
                    None => {
                        let id = loops.len();
                        header_of[s] = Some(id);
                        loops.push(Loop {
                            header: s,
                            members: Vec::new(),
                            parent: None,
                            size: 0,
                            exits: Vec::new(),
                            scale: 1.0,
                            entry: 0.0,
                            factor: 1.0,
                        });
                        let mut m = vec![false; n];
                        m[s] = true;
                        in_loop.push(m);
                        id
                    }
                };
                // Body: everything that reaches the latch without passing
                // through the header.
                let mut stack = vec![b];
                while let Some(x) = stack.pop() {
                    if in_loop[id][x] {
                        continue;
                    }
                    in_loop[id][x] = true;
                    walk += 1;
                    if walk > MAX_LOOP_WALK {
                        return bail("a4");
                    }
                    for &p in &preds[x] {
                        if rpo_idx[p] != usize::MAX {
                            stack.push(p);
                        }
                    }
                }
            }
        }
    }
    for (id, m) in in_loop.iter().enumerate() {
        loops[id].size = m.iter().filter(|&&x| x).count();
    }
    // Innermost loop per block and loop parents: visit loops by descending
    // size, so each block's last assignment is its smallest loop and a
    // loop's header is already owned by its smallest enclosing loop.
    let mut by_size: Vec<usize> = (0..loops.len()).collect();
    by_size.sort_by_key(|&id| core::cmp::Reverse(loops[id].size));
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for &id in &by_size {
        loops[id].parent = innermost[loops[id].header];
        for b in 0..n {
            if in_loop[id][b] {
                innermost[b] = Some(id);
            }
        }
    }
    for b in 0..n {
        if let Some(id) = innermost[b] {
            loops[id].members.push(b);
        }
    }
    // Edge probabilities.
    let is_back = |b: usize, s: usize| rpo_idx[s] <= rpo_idx[b];
    let counts: Vec<Option<u64>> = COUNTS.with(|c| c.borrow().clone());
    let count_of = |mut s: usize| -> Option<u64> {
        for _ in 0..4 {
            match counts.get(s).copied().flatten() {
                // A critical-edge block: as often as the edge it splits
                // (capped by its source below; its target may have other
                // predecessors).
                Some(u64::MAX) if succs[s].len() == 1 => s = succs[s][0],
                // A measured count wins over a static cold mark: the
                // marks come from shape rules (paths to a panic) and the
                // profile has seen the block run.
                Some(c) if c != u64::MAX => return Some(c),
                // No count: a cold block counts as never run, anything
                // else is unknown.
                _ => return cold[s].then_some(0),
            }
        }
        None
    };
    let prob: Vec<Vec<f64>> = (0..n)
        .map(|b| {
            let ss = &succs[b];
            if ss.is_empty() {
                return Vec::new();
            }
            // Measured: every successor counted (or, under
            // `PLIRON_PLACE_IMPUTE=1`, all but one when `counts[b]` is known),
            // and the branch ran.
            if counts.len() == n && ss.len() > 1 {
                static IMPUTE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let impute = *IMPUTE.get_or_init(|| std::env::var("PLIRON_PLACE_IMPUTE").as_deref() == Ok("1"));
                // An edge can carry no more than its source ran.
                let cap = counts[b].filter(|&c| c != u64::MAX);
                let mut cs: Vec<Option<u64>> =
                    ss.iter().map(|&s| count_of(s).map(|c| cap.map_or(c, |m| c.min(m)))).collect();
                if impute
                    && let Some(total) = cap
                {
                    let missing: Vec<usize> =
                        cs.iter().enumerate().filter(|(_, c)| c.is_none()).map(|(k, _)| k).collect();
                    if missing.len() == 1 {
                        let known: u64 = cs.iter().flatten().copied().sum();
                        cs[missing[0]] = Some(total.saturating_sub(known));
                    }
                }
                if cs.iter().all(|c| c.is_some()) {
                    let sum: u64 = cs.iter().map(|c| c.unwrap()).sum();
                    if sum > 0 {
                        // Never exactly 0: the walk below divides mass
                        // along every edge, and a path the profiled run
                        // skipped can still run.
                        let w: Vec<f64> = cs.iter().map(|c| (c.unwrap() as f64 / sum as f64).max(1e-4)).collect();
                        let t: f64 = w.iter().sum();
                        return w.into_iter().map(|x| x / t).collect();
                    }
                }
            }
            let any_back = ss.iter().any(|&s| is_back(b, s) && !cold[s]);
            let lp = innermost[b];
            // Staying in b's innermost loop (entering a sub-loop counts as
            // staying) against leaving it.
            let stays = |s: usize| lp.map_or(false, |l| in_loop[l][s]);
            let any_stay = ss.iter().any(|&s| !cold[s] && stays(s) && !is_back(b, s));
            let any_exit = ss.iter().any(|&s| !cold[s] && lp.is_some() && !stays(s));
            let any_hint = unlikely[b].iter().any(|&u| u);
            let eq_row: Vec<bool> = EQ_UNLIKELY.with(|e| {
                e.borrow().get(b).cloned().unwrap_or_default()
            });
            let any_eq = lp.is_some() && eq_row.iter().any(|&u| u);
            let w: Vec<f64> = ss
                .iter()
                .enumerate()
                .map(|(k, &s)| {
                    if cold[s] {
                        W_COLD
                    } else if is_back(b, s) {
                        if any_back { W_BACK } else { W_EVEN }
                    } else if any_back {
                        W_NOT_BACK
                    } else if any_hint {
                        if unlikely[b][k] { W_UNLIKELY } else { W_EVEN }
                    } else if any_stay && any_exit {
                        if stays(s) { W_BACK } else { W_NOT_BACK }
                    } else if any_eq {
                        if eq_row.get(k).copied().unwrap_or(false) { W_EQ_VAR } else { W_EVEN }
                    } else {
                        W_EVEN
                    }
                })
                .collect();
            let sum: f64 = w.iter().sum();
            w.into_iter().map(|x| x / sum).collect()
        })
        .collect();
    // Block frequencies by packaged loops, innermost first.
    let mut asc: Vec<usize> = (0..loops.len()).collect();
    asc.sort_by_key(|&id| loops[id].size);
    let mut rel = vec![0.0f64; n];
    // Distribute mass `m` from block `b` along edge to `s` within the loop
    // `lp` (None = function root): returns it to the caller's accumulators.
    fn distribute(
        lp: Option<usize>,
        s: usize,
        m: f64,
        loops: &mut [Loop],
        innermost: &[Option<usize>],
        in_loop: &[Vec<bool>],
        rel: &mut [f64],
        back: &mut f64,
        exits: &mut Vec<(usize, f64)>,
    ) {
        let header = lp.map(|l| loops[l].header);
        if Some(s) == header {
            *back += m;
            return;
        }
        if innermost[s] == lp {
            rel[s] += m;
            return;
        }
        // Inside this loop but in a sub-loop (its header, in a reducible
        // CFG), or outside this loop entirely.
        match (lp, innermost[s]) {
            (Some(l), Some(sl)) if in_loop[l][s] => {
                // Find the sub-loop of `l` that contains `s`.
                let mut id = sl;
                while loops[id].parent != Some(l) {
                    id = match loops[id].parent {
                        Some(p) => p,
                        None => break,
                    };
                }
                if loops[id].header == s {
                    loops[id].entry += m;
                } else {
                    exits.push((s, m));
                }
            }
            (None, Some(sl)) => {
                let mut id = sl;
                while let Some(p) = loops[id].parent {
                    id = p;
                }
                if loops[id].header == s {
                    loops[id].entry += m;
                } else {
                    exits.push((s, m));
                }
            }
            _ => exits.push((s, m)),
        }
    }
    let package = |lp: Option<usize>, loops: &mut Vec<Loop>, rel: &mut Vec<f64>| {
        // Blocks and sub-loop headers in this region, in RPO.
        let mut items: Vec<usize> = match lp {
            Some(l) => loops[l].members.clone(),
            None => (0..n).filter(|&b| innermost[b].is_none() && rpo_idx[b] != usize::MAX).collect(),
        };
        let subs: Vec<usize> = (0..loops.len()).filter(|&id| loops[id].parent == lp).collect();
        for &id in &subs {
            items.push(loops[id].header);
            loops[id].entry = 0.0;
        }
        items.sort_by_key(|&b| rpo_idx[b]);
        let start = match lp {
            Some(l) => loops[l].header,
            None => entry,
        };
        let mut back = 0.0;
        let mut exits: Vec<(usize, f64)> = Vec::new();
        for &b in &items {
            if b == start {
                rel[b] = 1.0;
            }
            if innermost[b] == lp {
                let m = rel[b];
                if m == 0.0 {
                    continue;
                }
                for (k, &s) in succs[b].iter().enumerate() {
                    distribute(lp, s, m * prob[b][k], loops, &innermost, &in_loop, rel, &mut back, &mut exits);
                }
            } else {
                // A sub-loop's header: package its exits.
                let id = subs.iter().copied().find(|&id| loops[id].header == b).unwrap();
                let e = loops[id].entry;
                if e == 0.0 {
                    continue;
                }
                let sub_exits = core::mem::take(&mut loops[id].exits);
                for &(t, m) in &sub_exits {
                    distribute(lp, t, e * m, loops, &innermost, &in_loop, rel, &mut back, &mut exits);
                }
                loops[id].exits = sub_exits;
            }
        }
        if let Some(l) = lp {
            let scale = if back >= 1.0 { SCALE_CAP } else { (1.0 / (1.0 - back)).min(SCALE_CAP) };
            loops[l].scale = scale;
            loops[l].exits = exits.into_iter().map(|(t, m)| (t, m * scale)).collect();
        }
    };
    for &id in &asc {
        package(Some(id), &mut loops, &mut rel);
    }
    package(None, &mut loops, &mut rel);
    for &id in &by_size {
        let f = match loops[id].parent {
            Some(p) => loops[p].factor,
            None => 1.0,
        };
        loops[id].factor = (f * loops[id].entry * loops[id].scale).min(FREQ_CAP);
    }
    let mut freq: Vec<f64> = (0..n)
        .map(|b| match innermost[b] {
            Some(l) => (loops[l].factor * rel[b]).min(FREQ_CAP),
            None => rel[b].min(FREQ_CAP),
        })
        .collect();
    // `PLIRON_PLACE_PIN` (default on since 2026-12-20; `=0` disables): where
    // a block has a measured count (PGO builds only — zero non-PGO effect),
    // its frequency is that count over the entry's, not what the walk
    // above propagated. The walk only sees successor shares: a loop all
    // of whose exits the profiled run took from count-less blocks, or
    // whose latch never left, comes out thousands of iterations long
    // (pulldown-cmark `scan_containers`: 64M modelled iterations where
    // the whole profile's largest count is 0.85M). A block without a
    // count is rescaled by its nearest counted dominator's correction.
    static PIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *PIN.get_or_init(|| std::env::var("PLIRON_PLACE_PIN").as_deref() != Ok("0"))
        && counts.len() == n
        && let Some(ec) = counts[entry].filter(|&c| c > 0 && c != u64::MAX)
    {
        let measured = |b: usize| counts[b].filter(|&c| c != u64::MAX).map(|c| c as f64 / ec as f64);
        let old = freq.clone();
        for b in 0..n {
            if rpo_idx[b] == usize::MAX {
                continue;
            }
            if let Some(m) = measured(b) {
                freq[b] = m.min(FREQ_CAP);
                continue;
            }
            let mut d = b;
            let mut steps = 0;
            while d != entry && idom[d] != usize::MAX && steps < 64 {
                d = idom[d];
                steps += 1;
                if let Some(m) = measured(d) {
                    if old[d] > 0.0 {
                        freq[b] = (old[b] * m / old[d]).min(FREQ_CAP);
                    }
                    break;
                }
            }
        }
    }
    Some(Freq { n, preds, rpo, rpo_idx, loops, asc, innermost, in_loop, prob, freq })
}

/// PLIRON (`PLIRON_PLACE_MERGE`, default `5`, `=0` off): multi-exit merge
/// deferral and hottest-arm fallthrough swap mode.
fn place_merge_mode() -> u8 {
    static MERGE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MERGE.get_or_init(|| {
        std::env::var("PLIRON_PLACE_MERGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5)
    })
}

/// `succs[b]` lists b's successors (with repeats for `br_table`); `cold[b]`
/// marks blocks that are emitted last anyway. Returns the emission order
/// of the non-cold blocks, entry first, or `None` to keep the old order.
/// `empty[b]`: b is only an unconditional jump (its label is aliased to the
/// target at emission), so it costs nothing wherever it is placed and is
/// never worth a fallthrough slot.
/// Returns the emission order of the non-cold blocks (entry first) and
/// the blocks that start a loop chain (aligned like loop headers), or
/// `None` to keep the old order.
/// `unlikely[b][k]`: the CLIF hinted successor `k` of `b` unlikely.
pub fn place(entry: usize, succs: &[Vec<usize>], cold: &[bool], empty: &[bool], unlikely: &[Vec<bool>]) -> Option<(Vec<usize>, Vec<bool>)> {
    // PLIRON diagnostics: `PLIRON_PLACE_DEBUG=1` (all functions) or a
    // substring of the mangled name — print the frequency model, bail
    // reason, and chosen order to stderr.
    static DBGF: std::sync::OnceLock<Option<alloc::string::String>> = std::sync::OnceLock::new();
    let dbg_on = DBGF
        .get_or_init(|| std::env::var("PLIRON_PLACE_DEBUG").ok())
        .as_deref()
        .map(|pat| {
            let cur = crate::PLIRON_FN_NAME.with(|s| s.borrow().clone());
            if pat == "1" { true } else { cur.contains(pat) }
        })
        .unwrap_or(false);
    let a = analyze(entry, succs, cold, unlikely);
    if a.is_none() && dbg_on {
        let cur = crate::PLIRON_FN_NAME.with(|s| s.borrow().clone());
        BAIL.with(|b| {
            std::eprintln!("place: BAIL {} why={} nblocks={}", cur, *b.borrow(), succs.len());
        });
    }
    let Freq { n, preds, rpo, rpo_idx, loops, asc, innermost, in_loop, prob, freq } = a?;

    // An empty jump block emits nothing (its label aliases the target), so
    // chains see through it: `res[b]` is the first non-empty block reached.
    let res: Vec<usize> = (0..n)
        .map(|b| {
            let mut t = b;
            let mut hops = 0;
            while empty[t] && hops < 8 {
                t = succs[t][0];
                hops += 1;
            }
            if empty[t] { b } else { t }
        })
        .collect();
    // Chains.
    let mut chain_of: Vec<usize> = (0..n).collect();
    let mut chains: Vec<Vec<usize>> = (0..n).map(|b| vec![b]).collect();
    // A chain that has been appended to another is no longer free.
    let mut free = vec![true; n];
    for b in 0..n {
        if cold[b] || empty[b] || rpo_idx[b] == usize::MAX {
            free[b] = false;
        }
    }
    let edge_w = |b: usize, k: usize| freq[b] * prob[b][k];
    // A predecessor through a back edge (later in RPO) is never waited for.
    let in_loop_back = |_lp: Option<usize>, p: usize, b: usize| rpo_idx[p] >= rpo_idx[b];
    // PLIRON (`PLIRON_LOOPFT=0` disables): on edge-weight ties prefer
    // a successor that can reach a loop — loop work stays on the
    // straight-line fetch path while a leaf/return arm takes the
    // out-of-line spot. Recursive hot loops otherwise pay a taken
    // front-end redirect per non-leaf call (~1.4x on fib).
    let loopft = std::env::var("PLIRON_LOOPFT").as_deref() != Ok("0");
    // PLIRON (`PLIRON_CLOSELATCH=0` off; default on since 2026-11-24):
    // prefer a successor that jumps back to this chain's head (the loop
    // latch) over an if-arm whose join it is not. See `closes` below.
    let closelatch = std::env::var("PLIRON_CLOSELATCH").as_deref() != Ok("0");
    let reach_loop: Vec<bool> = {
        let mut reach = vec![false; n];
        if loopft {
            let mut stack = Vec::new();
            for b in 0..n {
                if innermost[b].is_some() {
                    reach[b] = true;
                    stack.push(b);
                }
            }
            while let Some(b) = stack.pop() {
                for &p in &preds[b] {
                    if !reach[p] {
                        reach[p] = true;
                        stack.push(p);
                    }
                }
            }
        }
        reach
    };
    // Build the chain for region `lp`, starting at `start`.
    let build = |lp: Option<usize>, start: usize, chain_of: &mut Vec<usize>, chains: &mut Vec<Vec<usize>>, free: &mut Vec<bool>| {
        let in_region = |b: usize| match lp {
            Some(l) => in_loop[l][b],
            None => true,
        };
        let cur = chain_of[start];
        free[cur] = false;
        let mut placed_here = vec![false; n];
        for &b in &chains[cur] {
            placed_here[b] = true;
        }
        // Fallback when no successor can follow (MachineBlockPlacement's
        // rule): the hottest region block whose predecessors are all
        // placed, else the first unplaced region block in RPO. `pending`
        // counts a block's unplaced region predecessors; a block that
        // reaches zero goes on the heap (lazily validated when popped).
        let region_pred = |b: usize, p: usize| -> bool {
            !cold[p] && !empty[p] && rpo_idx[p] != usize::MAX && in_region(p) && p != b && !(lp.is_some() && b == start)
        };
        let mut pending = vec![0usize; n];
        let mut heap: alloc::collections::BinaryHeap<(OrdF, core::cmp::Reverse<usize>)> = alloc::collections::BinaryHeap::new();
        let mut rpo_cands: Vec<usize> = match lp {
            Some(l) => rpo.iter().copied().filter(|&b| in_loop[l][b] && !cold[b] && !empty[b]).collect(),
            None => rpo.iter().copied().filter(|&b| !cold[b] && !empty[b]).collect(),
        };
        rpo_cands.reverse();
        for &b in &rpo_cands {
            let mut k = 0;
            for &p in &preds[b] {
                // Through empty blocks: the real predecessor is the one
                // that jumps to the empty block.
                let mut q = p;
                let mut hops = 0;
                while empty[q] && hops < 8 {
                    match preds[q].first() {
                        Some(&pp) if preds[q].len() == 1 => q = pp,
                        _ => break,
                    }
                    hops += 1;
                }
                if region_pred(b, q) && !placed_here[q] && !in_loop_back(lp, q, b) {
                    k += 1;
                }
            }
            pending[b] = k;
        }
        let mut note_placed = |b: usize, pending: &mut Vec<usize>, heap: &mut alloc::collections::BinaryHeap<(OrdF, core::cmp::Reverse<usize>)>| {
            for &s in &succs[b] {
                let s = res[s];
                if pending[s] > 0 {
                    pending[s] -= 1;
                    if pending[s] == 0 {
                        heap.push((OrdF(freq[s]), core::cmp::Reverse(s)));
                    }
                }
            }
        };
        for b in 0..n {
            if placed_here[b] {
                note_placed(b, &mut pending, &mut heap);
            }
        }
        loop {
            let tail = *chains[cur].last().unwrap();
            let mut best: Option<(usize, (f64, bool, bool, bool))> = None;
            for (k, &s) in succs[tail].iter().enumerate() {
                let s = res[s];
                if cold[s] || empty[s] || !in_region(s) {
                    continue;
                }
                let c = chain_of[s];
                if c == cur || !free[c] || chains[c][0] != s {
                    continue;
                }
                let w = edge_w(tail, k);
                // A hotter unplaced predecessor should get `s` as its
                // fallthrough instead (MachineBlockPlacement's rule).
                // PLIRON (`PLIRON_PLACE_MERGE`, default `5`, `=0` off): also defer a
                // merge block `s` when its other unplaced non-back-edge
                // predecessors outweigh `tail -> s` (`=1|4`: `>`, `=2|3`: `>=`,
                // `=5`: `>` or any peer >= 0.25 * w), so switch/multi-exit arms
                // stay together and jump forward to `s` instead of getting
                // stranded after `s` with long backward jumps. `=3|4|5` also
                // swap the hottest single-succ arm in a contiguous run right
                // before `s`.
                let merge_mode = place_merge_mode();
                let mut better_pred = false;
                let mut unplaced_sum = 0.0f64;
                let mut unplaced_max = 0.0f64;
                for &p in &preds[s] {
                    if p == tail || cold[p] || !in_region(p) || placed_here[p] {
                        continue;
                    }
                    if chain_of[p] == c {
                        continue;
                    }
                    let pw: f64 = succs[p]
                        .iter()
                        .enumerate()
                        .filter(|&(_, &t)| res[t] == s)
                        .map(|(kk, _)| edge_w(p, kk))
                        .sum();
                    if pw > w {
                        better_pred = true;
                        break;
                    }
                    if merge_mode != 0 && !in_loop_back(lp, p, s) {
                        unplaced_sum += pw;
                        if pw > unplaced_max {
                            unplaced_max = pw;
                        }
                    }
                }
                if !better_pred && merge_mode != 0 {
                    if ((merge_mode == 1 || merge_mode == 4) && unplaced_sum > w)
                        || ((merge_mode == 2 || merge_mode == 3) && unplaced_sum >= w && unplaced_sum > 0.0)
                        || (merge_mode == 5 && (unplaced_sum > w || (unplaced_max > 0.0 && unplaced_max >= 0.25 * w)))
                    {
                        better_pred = true;
                    }
                }
                if better_pred {
                    continue;
                }
                // Ties go to a successor none of whose other predecessors
                // is unplaced (the arm of an if, not its join).
                let unplaced_other = preds[s].iter().any(|&p| p != tail && !placed_here[p] && !cold[p] && in_region(p) && chain_of[p] != c);
                // PLIRON (`PLIRON_CLOSELATCH=0` off): a successor that
                // jumps to this chain's head is the loop's latch —
                // placing it next makes the header's edge to it the
                // free fallthrough and keeps the body compact. Its
                // unplaced in-loop preds (the cold arm's merge) then pay
                // the taken branch, not the hot arm's. pulldown-cmark's
                // `scalar_iterate_special_bytes`: `brif is_special,
                // dispatch, latch` picked the dispatch arm on
                // `!unplaced_other` and ordinary bytes paid `cbz` +
                // `b.lo`, two taken branches per byte.
                let closes = closelatch
                    && succs[s].iter().any(|&t| res[t] == chains[cur][0]);
                let key = (w, reach_loop[s], closes, !unplaced_other);
                if best.map_or(true, |(_, bk)| key > bk) {
                    best = Some((s, key));
                }
            }
            let next = match best {
                Some((s, _)) => Some(s),
                None => {
                    let ok = |h: usize, chain_of: &Vec<usize>, chains: &Vec<Vec<usize>>, free: &Vec<bool>| {
                        let c = chain_of[h];
                        c != cur && free[c] && chains[c][0] == h && in_region(h)
                    };
                    let mut pick = None;
                    while let Some((_, core::cmp::Reverse(h))) = heap.pop() {
                        if ok(h, chain_of, chains, free) {
                            pick = Some(h);
                            break;
                        }
                    }
                    if pick.is_none() {
                        while let Some(h) = rpo_cands.pop() {
                            if ok(h, chain_of, chains, free) {
                                pick = Some(h);
                                break;
                            }
                        }
                    }
                    pick
                }
            };
            let Some(s) = next else { break };
            let c = chain_of[s];
            free[c] = false;
            let tail_chain = core::mem::take(&mut chains[c]);
            for &b in &tail_chain {
                chain_of[b] = cur;
                placed_here[b] = true;
                note_placed(b, &mut pending, &mut heap);
            }
            chains[cur].extend(tail_chain);
        }
        free[cur] = true;
        cur
    };
    // Expected branch cost of laying `order` out contiguously; `entry_mass`
    // is charged when the first block is not `header`.
    let layout_cost = |order: &[usize], header: usize, entry_mass: f64| -> f64 {
        let mut cost = 0.0;
        let mut in_chain = vec![false; n];
        for &b in order {
            in_chain[b] = true;
        }
        for (i, &b) in order.iter().enumerate() {
            if empty[b] {
                continue;
            }
            let mut next = order[i + 1..].iter().copied().find(|&x| !empty[x]);
            let ss: Vec<usize> = succs[b].iter().map(|&s| res[s]).collect();
            if next.is_none() {
                // The chain that follows this one will take the hottest
                // outside successor as its head.
                let mut best: Option<(usize, f64)> = None;
                for (k, &s) in ss.iter().enumerate() {
                    if !in_chain[s] && !cold[s] {
                        let w = prob[b][k];
                        if best.map_or(true, |(_, bw)| w > bw) {
                            best = Some((s, w));
                        }
                    }
                }
                next = best.map(|(s, _)| s);
            }
            let distinct: Vec<usize> = {
                let mut d: Vec<usize> = ss.clone();
                d.sort_unstable();
                d.dedup();
                d
            };
            match distinct.len() {
                0 => {}
                1 => {
                    if Some(distinct[0]) != next {
                        cost += freq[b] * (1.0 + COND_INST_COST);
                    }
                }
                2 => {
                    cost += freq[b] * COND_INST_COST;
                    let mut both = true;
                    for (k, &s) in ss.iter().enumerate() {
                        if Some(s) != next {
                            cost += freq[b] * prob[b][k];
                        } else {
                            both = false;
                        }
                    }
                    if both {
                        cost += freq[b] * COND_INST_COST;
                    }
                }
                _ => cost += freq[b],
            }
        }
        if order.iter().copied().find(|&x| !empty[x]) != Some(res[header]) {
            cost += entry_mass;
        }
        cost
    };
    let has_counts = COUNTS.with(|c| c.borrow().len() == n);
    // Loop rotation at emission (`PLIRON_PLACE_ROT`): default-on when PGO
    // counts are present (zero non-PGO effect; `=1` forces on non-PGO too,
    // `=0` disables). On non-PGO builds it can cost a taken jump per loop
    // entry that IR-level `looprot` avoids, so static builds keep it off.
    static ROT: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    let rotate = match *ROT.get_or_init(|| match std::env::var("PLIRON_PLACE_ROT").as_deref() {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        _ => None,
    }) {
        Some(b) => b,
        None => has_counts,
    };
    let mut heads = vec![false; n];
    for &id in &asc {
        let h = loops[id].header;
        let c = build(Some(id), h, &mut chain_of, &mut chains, &mut free);
        // Rotate to the cheapest layout.
        let len = chains[c].len();
        if rotate && len >= 2 && len <= MAX_ROTATE && h != entry {
            let entry_mass: f64 = preds[h]
                .iter()
                .filter(|&&p| !in_loop[id][p])
                .map(|&p| succs[p].iter().enumerate().filter(|&(_, &t)| t == h).map(|(k, _)| edge_w(p, k)).sum::<f64>())
                .sum();
            let base = layout_cost(&chains[c], h, entry_mass);
            let mut best = (base, 0usize);
            let mut rot = chains[c].clone();
            for r in 1..len {
                rot.rotate_left(1);
                if empty[rot[0]] || (has_counts && freq[rot[0]] < 0.5 * freq[h]) {
                    continue;
                }
                let cost = layout_cost(&rot, h, entry_mass);
                if cost < best.0 - 1e-9 {
                    best = (cost, r);
                }
            }
            if best.1 != 0 {
                chains[c].rotate_left(best.1);
            }
        }
        if let Some(&first) = chains[c].first() {
            heads[first] = true;
        }
    }
    let root = build(None, entry, &mut chain_of, &mut chains, &mut free);
    let mut order = core::mem::take(&mut chains[root]);
    // Anything left (unreachable from the entry through hot edges).
    let mut rest: Vec<usize> = (0..n).filter(|&b| free[b] && b != root).collect();
    rest.sort_by(|&a, &b| freq[chains[b][0]].partial_cmp(&freq[chains[a][0]]).unwrap_or(core::cmp::Ordering::Equal));
    for c in rest {
        order.extend(core::mem::take(&mut chains[c]));
    }
    // `PLIRON_PLACEFIX` (opt-in): every non-cold block exactly once. An
    // empty block can itself be a chain head (a jump-only loop forwarder
    // header), so the empties are not all still waiting for a slot:
    // appending them wholesale duplicates the ones already placed, the
    // length check in vcode fails, and the whole placement is discarded —
    // exactly the hot multi-loop functions placement matters most for.
    static FIX: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FIX.get_or_init(|| std::env::var("PLIRON_PLACEFIX").as_deref() != Ok("0")) {
        let mut in_order = vec![false; n];
        for &b in &order {
            in_order[b] = true;
        }
        order.extend((0..n).filter(|&b| !cold[b] && !in_order[b]));
    } else {
        order.extend((0..n).filter(|&b| empty[b] && !cold[b] && rpo_idx[b] != usize::MAX));
    }
    if order.first() != Some(&entry) {
        return None;
    }
    // PLIRON (`PLIRON_PLACE_MERGE=3|4|5`, default `5`, `=0` off): when a
    // contiguous run of single-successor blocks all jump to the immediately
    // following merge block `s`, put the hottest one last so it gets the
    // fallthrough slot (safe to swap with the last block when neither is
    // fallen into).
    if matches!(place_merge_mode(), 3 | 4 | 5) {
        let jumps_only_to = |b: usize, s: usize| -> bool {
            !empty[b] && !cold[b] && !heads[b] && succs[b].len() == 1 && res[succs[b][0]] == s
        };
        let is_ft_from_prev = |ord: &[usize], idx: usize| -> bool {
            let mut p = idx;
            while p > 0 {
                p -= 1;
                let prev = ord[p];
                if !empty[prev] {
                    let cur = ord[idx];
                    return succs[prev].iter().any(|&t| res[t] == cur);
                }
            }
            true
        };
        let mut i = 1;
        while i < order.len() {
            let s = order[i];
            if empty[s] || cold[s] {
                i += 1;
                continue;
            }
            let mut k = i;
            while k > 1 && jumps_only_to(order[k - 1], s) {
                k -= 1;
            }
            if i - k >= 2 {
                let last = i - 1;
                if !is_ft_from_prev(&order, last) {
                    let mut best_j = last;
                    for j in k..last {
                        if !is_ft_from_prev(&order, j) && freq[order[j]] > freq[order[best_j]] {
                            best_j = j;
                        }
                    }
                    if best_j != last {
                        order.swap(best_j, last);
                    }
                }
            }
            i += 1;
        }
    }
    // `PLIRON_PLACE_OPT` (default on since 2026-12-20; `=0` disables): local
    // search on the finished order.
    // The chain walk commits greedily; a block whose likeliest successor
    // ended up elsewhere pays a taken transfer on its hottest edge. For
    // each such block, try moving the successor's fallthrough run (the
    // successor and the blocks that already follow it by their own
    // likeliest edges) to right behind the block, and keep the move when
    // the order's expected taken-transfer mass drops. Quadratic, so only
    // for functions up to `MAX_OPT` placed blocks; up to 3 passes.
    static OPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    const MAX_OPT: usize = 320;
    if *OPT.get_or_init(|| std::env::var("PLIRON_PLACE_OPT").as_deref() != Ok("0")) && order.len() <= MAX_OPT {
        let hottest = |b: usize| -> Option<usize> {
            let mut best: Option<(f64, usize)> = None;
            for (k, &t) in succs[b].iter().enumerate() {
                if best.is_none_or(|(w, _)| prob[b][k] > w) {
                    best = Some((prob[b][k], res[t]));
                }
            }
            best.map(|(_, t)| t)
        };
        static OPT_JMP: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let opt_jmp = *OPT_JMP.get_or_init(|| match std::env::var("PLIRON_PLACE_OPT_JMP").as_deref() {
            Ok("0") => 0,
            Ok("1") => 1,
            Ok("2") => 2,
            _ => 2,
        });
        let cost = |order: &[usize]| -> f64 {
            let mut next = vec![usize::MAX; n];
            let mut prev: Option<usize> = None;
            for &b in order {
                if empty[b] {
                    continue;
                }
                if let Some(p) = prev {
                    next[p] = b;
                }
                prev = Some(b);
            }
            let mut c = 0.0;
            for &b in order {
                if empty[b] {
                    continue;
                }
                for (k, &t) in succs[b].iter().enumerate() {
                    if res[t] != next[b] {
                        c += edge_w(b, k);
                    }
                }
                if opt_jmp == 1 {
                    if succs[b].len() == 1 && res[succs[b][0]] != next[b] {
                        c += freq[b] * COND_INST_COST;
                    }
                } else if opt_jmp == 2 {
                    let mut s0 = usize::MAX;
                    let mut s1 = usize::MAX;
                    let mut ndist = 0u8;
                    let mut any_ft = false;
                    for &t in &succs[b] {
                        let rt = res[t];
                        if rt == next[b] {
                            any_ft = true;
                        }
                        if ndist == 0 {
                            s0 = rt;
                            ndist = 1;
                        } else if ndist == 1 && rt != s0 {
                            s1 = rt;
                            ndist = 2;
                        } else if ndist == 2 && rt != s0 && rt != s1 {
                            ndist = 3;
                        }
                    }
                    if matches!(ndist, 1 | 2) && !any_ft {
                        c += freq[b] * COND_INST_COST;
                    }
                }
            }
            c
        };
        let mut cur = cost(&order);
        for _pass in 0..3 {
            let mut improved = false;
            let mut i = 0;
            while i < order.len() {
                let b = order[i];
                i += 1;
                if empty[b] || freq[b] <= 0.0 {
                    continue;
                }
                let Some(s) = hottest(b) else { continue };
                if s == entry || s == b || cold[s] || empty[s] {
                    continue;
                }
                let Some(ps) = order.iter().position(|&x| x == s) else { continue };
                // Already the next placed block?
                if order[i..].iter().find(|&&x| !empty[x]) == Some(&s) {
                    continue;
                }
                // The run that follows `s` by likeliest edges.
                let mut end = ps + 1;
                while end < order.len() {
                    let x = order[end - 1];
                    if order[end] == b || hottest(x) != Some(order[end]) {
                        break;
                    }
                    end += 1;
                }
                if (ps..end).contains(&(i - 1)) {
                    continue;
                }
                let run: Vec<usize> = order[ps..end].to_vec();
                let mut trial: Vec<usize> = Vec::with_capacity(order.len());
                for (j, &x) in order.iter().enumerate() {
                    if (ps..end).contains(&j) {
                        continue;
                    }
                    trial.push(x);
                    if x == b {
                        trial.extend(run.iter().copied());
                    }
                }
                let c = cost(&trial);
                if c < cur * (1.0 - 1e-6) - 1e-9 {
                    order = trial;
                    cur = c;
                    improved = true;
                    // `b` may have moved: rescan from the start of the order.
                    i = 0;
                }
            }
            if !improved {
                break;
            }
        }
    }
    if dbg_on {
        let mut s = alloc::string::String::new();
        for b in 0..n {
            let ss: Vec<alloc::string::String> = succs[b]
                .iter()
                .enumerate()
                .map(|(k, &t)| alloc::format!("{}@{:.2}", t, prob[b][k]))
                .collect();
            let cnt = COUNTS.with(|c| c.borrow().get(b).copied().flatten());
            s.push_str(&alloc::format!(
                "place: b{} count={} freq={:.3} loop={:?}{}{} -> {}\n",
                b,
                match cnt {
                    Some(u64::MAX) => alloc::string::String::from("edge"),
                    Some(c) => alloc::format!("{c}"),
                    None => alloc::string::String::from("-"),
                },
                freq[b],
                innermost[b],
                if cold[b] { " cold" } else { "" },
                if empty[b] { " empty" } else { "" },
                ss.join(" ")
            ));
        }
        let cur = crate::PLIRON_FN_NAME.with(|s2| s2.borrow().clone());
        s.push_str(&alloc::format!("place: order {:?}\nplace: fn {} loops {:?}\n", order, cur, loops.iter().map(|l| (l.header, l.size, l.scale)).collect::<alloc::vec::Vec<_>>()));
        std::eprint!("{}", s);
    }
    Some((order, heads))
}

