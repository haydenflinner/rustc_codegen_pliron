//! Batch use index: one O(fn) scan answering every "where is `v`
//! used" for the rest of a pass phase, instead of a `layout.blocks()`
//! walk per query — the O(candidate × fn) pattern that made lcse's
//! `uses_of`, `reap_dead`, `split_niche_tests`, `rebind_exports`, and
//! `memspec` each go quadratic independently.
//!
//! Snapshot semantics: mutating the function invalidates it — rebuild
//! alongside cfg/domtree, at the same point in the pass.

use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Block, Function, Inst, Value, ValueDef};

/// Batch dead-inst elimination: one use-count walk, then each kill
/// decrements its operands' counts and enqueues any def whose last use
/// just died — O(fn + killed×args) instead of the O(dead-chain-depth ×
/// fn) of rescanning the function per round (`sweep_dead`/
/// `remove_dead_insts` both did that, from ~10 call sites).
/// `killable` is the caller's keep-if-predicate (e.g. `pure_op`,
/// `removable`); results are cleared on removal.
pub fn worklist_dce(func: &mut Function, killable: impl Fn(&Function, Inst) -> bool) -> usize {
    // PLIRON: dense per-value counts (`v.index()`) beat hashing per use —
    // this map is rebuilt on every call and callers are per-round.
    let mut uses = vec![0u32; func.dfg.num_values()];
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                uses[func.dfg.resolve_aliases(v).index()] += 1;
            }
        }
    }
    let mut work: Vec<Inst> = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .filter(|&i| {
            func.dfg
                .inst_results(i)
                .iter()
                .all(|&r| uses[func.dfg.resolve_aliases(r).index()] == 0)
                && killable(func, i)
        })
        .collect();
    let mut n = 0;
    let mut vals: Vec<Value> = Vec::new();
    while let Some(i) = work.pop() {
        // Skip insts already removed by an earlier wave, and defs pushed
        // when one result died while a sibling result stayed live.
        if func.layout.inst_block(i).is_none()
            || func
                .dfg
                .inst_results(i)
                .iter()
                .any(|&r| uses[func.dfg.resolve_aliases(r).index()] > 0)
        {
            continue;
        }
        vals.clear();
        vals.extend(func.dfg.inst_values(i));
        for &v in &vals {
            let rv = func.dfg.resolve_aliases(v);
            let u = &mut uses[rv.index()];
            *u -= 1;
            if *u == 0 {
                if let ValueDef::Result(d, _) = func.dfg.value_def(rv) {
                    if killable(func, d) {
                        work.push(d);
                    }
                }
            }
        }
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
        n += 1;
    }
    n
}

pub struct Uses {
    /// CSR over resolved values: uses of `v` are
    /// `flat[off[v.index()]..off[v.index() + 1]]` in layout order —
    /// a dense index beats hashing per lookup and per-use `Vec`
    /// allocation during build.
    off: Vec<u32>,
    flat: Vec<(Block, Inst)>,
}

impl Uses {
    /// Plain index — use `build` when the same walk must feed extra
    /// per-use tables (memspec's def-site map).
    pub fn new(func: &Function) -> Self {
        Self::build(func, |_, _, _| {})
    }

    /// `(block, inst)` sites using `v`, in layout order. `v` must be
    /// resolved — an unresolved alias reads as unused, same as a hash
    /// lookup miss did.
    pub fn sites(&self, v: Value) -> &[(Block, Inst)] {
        self.sites_idx(v.index())
    }

    /// `sites` by raw value index — callers that already hold
    /// `.index()` of a resolved value.
    pub fn sites_idx(&self, i: usize) -> &[(Block, Inst)] {
        if i + 1 < self.off.len() {
            &self.flat[self.off[i] as usize..self.off[i + 1] as usize]
        } else {
            &[]
        }
    }

    /// One histogram pass plus direct CSR scatter into `flat` — avoids
    /// allocating and repeatedly growing a 12-byte/use `(u32, Block, Inst)`
    /// staging buffer. The histogram pass records each use's resolved
    /// index (4 bytes a use, `u32::MAX` closing each inst) and each inst's
    /// `(block, inst)` site, so the scatter replays them instead of walking
    /// the layout, `inst_values` and alias chains a second time. Counts go
    /// in `off[v]` and the prefix is inclusive (bucket ends); the scatter
    /// runs backwards, decrementing each cursor to its bucket's start, so
    /// every bucket still lists its sites in layout order and no pass is
    /// needed to shift the ends back into starts.
    pub fn build(func: &Function, mut extra: impl FnMut(Value, Block, Inst)) -> Self {
        let n = func.dfg.num_values();
        let mut off = vec![0u32; n + 1];
        let ni = func.dfg.num_insts();
        let mut seq: Vec<u32> = Vec::with_capacity(ni * 3);
        let mut at: Vec<(Block, Inst)> = Vec::with_capacity(ni);
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    off[v.index()] += 1;
                    extra(v, b, i);
                    seq.push(v.index() as u32);
                }
                seq.push(u32::MAX);
                at.push((b, i));
            }
        }
        for i in 1..n {
            off[i] += off[i - 1];
        }
        let total = if n == 0 { 0 } else { off[n - 1] as usize };
        off[n] = total as u32;
        if total == 0 {
            return Self {
                off,
                flat: Vec::new(),
            };
        }
        let mut flat = vec![(Block::new(0), Inst::new(0)); total];
        let mut site = (Block::new(0), Inst::new(0));
        let mut ii = at.len();
        for &idx in seq.iter().rev() {
            if idx == u32::MAX {
                ii -= 1;
                site = at[ii];
                continue;
            }
            let p = &mut off[idx as usize];
            *p -= 1;
            flat[*p as usize] = site;
        }
        Self { off, flat }
    }

    /// `v` still referenced anywhere. Removals only delete uses, so a
    /// snapshot taken before a dead-code sweep stays conservative.
    pub fn is_used(&self, v: Value) -> bool {
        !self.sites(v).is_empty()
    }

    /// Any use of `v` outside block `home`.
    pub fn escapes(&self, v: Value, home: Block) -> bool {
        self.sites(v).iter().any(|&(b, _)| b != home)
    }
}
