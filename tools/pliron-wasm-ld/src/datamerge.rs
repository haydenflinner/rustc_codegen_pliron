//! Identical-constant merging (`PLIRON_WASM_DATAMERGE`): live data objects
//! the backend flags `MERGEABLE` (rustc's anonymous constant allocations,
//! `unnamed_addr`: no program can tell two copies from one) that hold the
//! same bytes at the same alignment, with relocations to the same targets,
//! share one address. Each CGU emits its own copy of a constant it uses
//! (a panic `Location`'s file name, a format string piece), so a program
//! carried the same path string once per CGU that could panic there.
//!
//! Targets are compared by class: a `Location` pointing at a merged string
//! merges with the other `Location`s pointing at copies of it. Classes are
//! refined from "all distinct" upwards (one hash pass per round), so a
//! cycle of constants that only point at each other stays unmerged; that
//! costs bytes, never correctness. Function targets compare by definition.

use crate::{DataObj, Def, INIT_ARRAY, MERGEABLE, USED};
use rustc_hash::FxHashMap as HashMap;
use rustc_hash::FxHashSet as HashSet;

/// Rounds of class refinement: a chain of constants pointing at constants
/// deeper than this keeps its outer copies.
const MAX_ROUNDS: usize = 8;

#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) candidates: usize,
    pub(crate) merged: usize,
    pub(crate) bytes: usize,
    pub(crate) rounds: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Target {
    Data(usize, usize),
    Func(usize, u32),
    Other,
}

/// `(object, data)` -> its representative, for every merged object that is
/// not its own representative. Representatives come first in link order,
/// so the layout meets one before any object that maps to it.
pub(crate) fn merge(
    objs: &[crate::Obj<'_>],
    included: &[usize],
    live_d: &HashSet<(usize, usize)>,
    resolve: &dyn Fn(usize, &str) -> Option<Def>,
) -> (HashMap<(usize, usize), (usize, usize)>, Stats) {
    let mut st = Stats::default();
    let cand = |d: &DataObj| d.flags & MERGEABLE != 0 && d.flags & (INIT_ARRAY | USED) == 0;
    let mut order: Vec<(usize, usize)> = Vec::new();
    for &oi in included {
        for (di, d) in objs[oi].data.iter().enumerate() {
            if cand(d) && live_d.contains(&(oi, di)) {
                order.push((oi, di));
            }
        }
    }
    st.candidates = order.len();
    // Resolved relocation targets, once.
    let targets: Vec<Vec<Target>> = order
        .iter()
        .map(|&(oi, di)| {
            objs[oi].data[di]
                .relocs
                .iter()
                .map(|(_, func, sym, _)| match (resolve(oi, sym), func) {
                    (Some(Def::Data(o, d)), false) if objs[o].data_sym_off.get(sym).is_none() => {
                        Target::Data(o, d)
                    }
                    (Some(Def::Func(o, f)), true) => Target::Func(o, f),
                    _ => Target::Other,
                })
                .collect()
        })
        .collect();
    // An object whose relocation target is not plain (an aliased symbol
    // inside another object, an import) never merges.
    let plain: Vec<bool> = targets.iter().map(|t| !t.contains(&Target::Other)).collect();
    let mut rep: HashMap<(usize, usize), (usize, usize)> = HashMap::default();
    let class = |rep: &HashMap<(usize, usize), (usize, usize)>, t: Target| match t {
        Target::Data(o, d) => Target::Data(rep.get(&(o, d)).map_or(o, |r| r.0), rep.get(&(o, d)).map_or(d, |r| r.1)),
        t => t,
    };
    loop {
        st.rounds += 1;
        let mut first: HashMap<(u32, &[u8], Vec<(u32, bool, Target, i32)>), (usize, usize)> =
            HashMap::default();
        let mut next: HashMap<(usize, usize), (usize, usize)> = HashMap::default();
        for (k, &(oi, di)) in order.iter().enumerate() {
            if !plain[k] {
                continue;
            }
            let d = &objs[oi].data[di];
            let relocs = d
                .relocs
                .iter()
                .zip(&targets[k])
                .map(|((off, func, _, add), &t)| (*off, *func, class(&rep, t), *add))
                .collect();
            let r = *first.entry((d.align, &d.bytes, relocs)).or_insert((oi, di));
            if r != (oi, di) {
                next.insert((oi, di), r);
            }
        }
        let done = next == rep || st.rounds >= MAX_ROUNDS;
        rep = next;
        if done {
            break;
        }
    }
    st.merged = rep.len();
    st.bytes = rep.keys().map(|&(o, d)| objs[o].data[d].bytes.len()).sum();
    (rep, st)
}
