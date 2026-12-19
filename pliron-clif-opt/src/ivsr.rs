//! Strength-reduce `base + index * stride` onto a pointer induction variable
//! (`PLIRON_IVSR=1`, opt-in).
//!
//! brotli's shortest-path loop reads `nodes[i + 1]` (20-byte nodes) on
//! every position: `v = (i + 1) * 20 + nodes` each iteration. On aarch64
//! that is a `madd` of the index with the base, plus the base reloaded from
//! its spill slot and the stride rematerialized, where LLVM's loop strength
//! reduction carries the address itself (`add x8, x19, x25`):
//!
//! ```text
//! H(i, ..):   a = iadd B, imul(iadd(i, 1), 20)      H(i, .., p):   a = p
//!             ...                                →                 ...
//!             jump H(i + 1, ..)                                    jump H(i + 1, .., p + 20)
//!   entry:    jump H(i0, ..)                           entry:      jump H(i0, .., B + 20*i0 + 20)
//! ```
//!
//! Rule: a loop header's integer parameter `i` whose every back-edge
//! argument is `i + c` (one constant `c`, as linear forms), and in-loop
//! `iadd X, B` (`B` defined outside the loop) with `X ≡ S*i + k` (linear
//! form with the single leaf `i`, `S` not a power of two: a power of two
//! folds into the address mode already), when no header parameter already
//! steps by `S*c`. One new header parameter `p` per
//! `(i, B, S)` holds `B + S*i + k0` on every trip: the entry edges pass it
//! computed from their `i` argument, the back edges `p + S*c`; each
//! address becomes `p` or `p + (k - k0)`, when one of the group's addresses
//! is computed on every trip (its block dominates each latch). Everything is wrapping
//! arithmetic, so the rewrite is exact. Only headers whose predecessors
//! end in `jump` or `brif`. Linear in the loop bodies.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    types, Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use rustc_hash::FxHashMap;

use crate::ivptr::lin;
use crate::pipeline::{Analysis, CfgDtLa};

/// The smallest loop taken (`PLIRON_IVSR_MIN`, instructions, inner loops
/// included; default 0, every loop). aarch64's `madd` computes `i*S + base`
/// in one instruction, so the rewrite pays where the base or the stride
/// were spilled or rematerialized (brotli's per-position loop) and costs a
/// register and the entry's multiply elsewhere (lol_html's attribute loops,
/// html-rewriter +0.10%). Loop size did not separate the two (brotli's
/// `UpdateNodes` win is a 19-instruction loop, the html losers 6 and 18).
const MIN_LOOP: usize = 0;

/// Address instructions rewritten per function.
const MAX_REWRITES: usize = 256;

/// A rewrite group: one new pointer parameter.
struct Group {
    header: Block,
    iv: Value,
    /// Loop-invariant linear base: `sum(coef * val)`. Single `(base, 1)` on the
    /// default path; multiple terms under `PLIRON_IVSR_INV=1`.
    inv: Vec<(Value, i64)>,
    stride: i64,
    /// The constant part of the first address (`k0`).
    k0: i64,
    /// Back-edge step of `iv`.
    step: i64,
    /// (address instruction, its constant part `k`).
    uses: Vec<(Inst, i64)>,
    /// Instructions in the loop (for the trace).
    lsize: usize,
}

fn is_pow2(s: i64) -> bool {
    s != 0 && (s.unsigned_abs() & (s.unsigned_abs() - 1)) == 0
}

pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    run_with(func, an, pliron_cfg::env_get("PLIRON_IVSR_MIN").and_then(|v| v.parse().ok()).unwrap_or(MIN_LOOP))
}

/// `min_size`: the smallest loop (instructions, inner loops included) taken.
pub fn run_with(func: &mut Function, an: &mut Analysis, min_size: usize) -> usize {
    // `PLIRON_IVSR_POW2=<min>` (opt-in experiment): a power-of-two stride of
    // at least `<min>` is rewritten too. The exemption assumes the scale
    // folds into the access's addressing mode, but aarch64 scales at most by
    // the access size: a 16-byte stride over 4/8-byte fields materializes
    // `lsl`+`add` per trip (brotli's HistogramPair compaction loop).
    let pow2_min: u64 = pliron_cfg::env_get("PLIRON_IVSR_POW2").and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    run_with_pow2(func, an, min_size, pow2_min)
}

/// `pow2_min`: power-of-two strides of at least this are rewritten too
/// (`u64::MAX`: never, the long-standing rule).
pub fn run_with_pow2(func: &mut Function, an: &mut Analysis, min_size: usize, pow2_min: u64) -> usize {
    let inv_on = pliron_cfg::env_is("PLIRON_IVSR_INV", "1");
    let mut groups: Vec<Group> = Vec::new();
    {
        let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        // Instructions per loop, inner loops included: each block adds its
        // count to its innermost loop and every loop around it.
        let mut size: FxHashMap<cranelift_codegen::loop_analysis::Loop, usize> = FxHashMap::default();
        for b in func.layout.blocks() {
            let n = func.layout.block_insts(b).count();
            let mut l = la.innermost_loop(b);
            while let Some(x) = l {
                *size.entry(x).or_default() += n;
                l = la.loop_parent(x);
            }
        }
        for lp in la.loops() {
            let h = la.loop_header(lp);
            let lsize = size.get(&lp).copied().unwrap_or(0);
            if lsize < min_size {
                continue;
            }
            // Header predecessors: all `jump`/`brif`; split in/out of loop.
            let mut back: Vec<Block> = Vec::new();
            let mut entry: Vec<Block> = Vec::new();
            let mut ok = true;
            for pred in cfg.pred_iter(h) {
                let t = pred.inst;
                if !matches!(func.dfg.insts[t].opcode(), Opcode::Jump | Opcode::Brif) {
                    ok = false;
                    break;
                }
                if la.is_in_loop(pred.block, lp) {
                    back.push(pred.block);
                } else {
                    entry.push(pred.block);
                }
            }
            if !ok || back.is_empty() || entry.is_empty() {
                continue;
            }
            // Induction params: every back-edge arg is `param + c`.
            let params: Vec<Value> = func.dfg.block_params(h).to_vec();
            let mut step: FxHashMap<Value, i64> = FxHashMap::default();
            'p: for (k, &pv) in params.iter().enumerate() {
                if func.dfg.value_type(pv) != types::I64 {
                    continue;
                }
                let mut c: Option<i64> = None;
                for &b in &back {
                    let t = func.layout.last_inst(b).unwrap();
                    for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                        if bc.block(&func.dfg.value_lists) != h {
                            continue;
                        }
                        let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(k) else { continue 'p };
                        let l = lin(func, a, 0);
                        if l.t.len() != 1 || l.t[0] != (pv, 1) {
                            continue 'p;
                        }
                        match c {
                            None => c = Some(l.k),
                            Some(x) if x == l.k => {}
                            _ => continue 'p,
                        }
                    }
                }
                if let Some(c) = c {
                    if c != 0 {
                        step.insert(pv, c);
                    }
                }
            }
            if step.is_empty() {
                continue;
            }
            let in_loop = |v: Value, func: &Function| -> bool {
                let b = match func.dfg.value_def(v) {
                    ValueDef::Result(i, _) => func.layout.inst_block(i),
                    ValueDef::Param(b, _) => Some(b),
                    _ => None,
                };
                b.is_some_and(|b| la.is_in_loop(b, lp))
            };
            // Values passed back to the header: an address among them is a
            // pointer the loop already carries, only rebuilt from the index
            // each trip (lol_html's selector VM: `p' = base + 120*(i + 1)`).
            // Replacing it adds a second register for the same pointer.
            let mut carried: rustc_hash::FxHashSet<Value> = rustc_hash::FxHashSet::default();
            for &b in &back {
                let t = func.layout.last_inst(b).unwrap();
                for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                    if bc.block(&func.dfg.value_lists) == h {
                        for a in bc.args(&func.dfg.value_lists) {
                            if let BlockArg::Value(a) = a {
                                carried.insert(func.dfg.resolve_aliases(a));
                            }
                        }
                    }
                }
            }
            // Under `PLIRON_IVSR_INV=1`, only rewrite `iadd`s that actually
            // feed a load/store address, so index temporaries like
            // `v754 + (i << 1)` don't spawn dead IVs.
            let mut mem_addrs: rustc_hash::FxHashSet<Value> = rustc_hash::FxHashSet::default();
            if inv_on {
                for b in func.layout.blocks() {
                    if !la.is_in_loop(b, lp) || la.innermost_loop(b) != Some(lp) {
                        continue;
                    }
                    for inst in func.layout.block_insts(b) {
                        match func.dfg.insts[inst] {
                            InstructionData::Load { arg, .. } => {
                                mem_addrs.insert(func.dfg.resolve_aliases(arg));
                            }
                            InstructionData::Store { args, .. } => {
                                mem_addrs.insert(func.dfg.resolve_aliases(args[1]));
                            }
                            _ => {}
                        }
                    }
                }
            }
            // Candidates in the loop's blocks.
            let first_group = groups.len();
            let mut local: FxHashMap<(Value, Vec<(Value, i64)>, i64), usize> = FxHashMap::default();
            for b in func.layout.blocks() {
                if !la.is_in_loop(b, lp) {
                    continue;
                }
                // Only the innermost loop's own blocks: an inner loop's
                // header handles its own.
                if la.innermost_loop(b) != Some(lp) {
                    continue;
                }
                for inst in func.layout.block_insts(b) {
                    let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[inst] else { continue };
                    let res = func.dfg.first_result(inst);
                    if func.dfg.value_type(res) != types::I64
                        || carried.contains(&res)
                    {
                        continue;
                    }
                    let mut matched = false;
                    for (bi, xi) in [(0, 1), (1, 0)] {
                        let base = func.dfg.resolve_aliases(args[bi]);
                        if in_loop(base, func) {
                            continue;
                        }
                        let l = lin(func, args[xi], 0);
                        if l.t.len() != 1 {
                            continue;
                        }
                        let (iv, s) = l.t[0];
                        let Some(&c) = step.get(&iv) else { continue };
                        if s == 1 || s == -1 || (is_pow2(s) && s.unsigned_abs() < pow2_min) {
                            continue;
                        }
                        // A header parameter already stepping by `S*c` is
                        // the pointer IV (lol_html's selector VM carries
                        // its 120-byte stack cursor): a second one is a
                        // register more for the same work.
                        let sc = s.wrapping_mul(c);
                        if step.values().any(|&x| x == sc) {
                            continue;
                        }
                        let key = (iv, vec![(base, 1)], s);
                        let g = *local.entry(key).or_insert_with(|| {
                            groups.push(Group { header: h, iv, inv: vec![(base, 1)], stride: s, k0: l.k, step: c, uses: Vec::new(), lsize });
                            groups.len() - 1
                        });
                        groups[g].uses.push((inst, l.k));
                        matched = true;
                        break;
                    }
                    if !matched && inv_on && mem_addrs.contains(&res) {
                        let l = lin(func, res, 0);
                        let mut iv_term: Option<(Value, i64)> = None;
                        let mut inv: Vec<(Value, i64)> = Vec::new();
                        let mut ok_l = true;
                        for &(v, coef) in &l.t {
                            if step.contains_key(&v) {
                                if iv_term.is_some() {
                                    ok_l = false;
                                    break;
                                }
                                iv_term = Some((v, coef));
                            } else if !in_loop(v, func) {
                                inv.push((v, coef));
                            } else {
                                ok_l = false;
                                break;
                            }
                        }
                        if ok_l && !inv.is_empty() {
                            if let Some((iv, s)) = iv_term {
                                let c = step[&iv];
                                let sc = s.wrapping_mul(c);
                                if s != 1 && s != -1 && !step.values().any(|&x| x == sc) {
                                    let key = (iv, inv.clone(), s);
                                    let g = *local.entry(key).or_insert_with(|| {
                                        groups.push(Group { header: h, iv, inv, stride: s, k0: l.k, step: c, uses: Vec::new(), lsize });
                                        groups.len() - 1
                                    });
                                    groups[g].uses.push((inst, l.k));
                                }
                            }
                        }
                    }
                }
            }
            // The new parameter is live on every trip, so a group pays only
            // when one of its addresses is computed on every trip too (its
            // block dominates each latch): an address in a conditional arm
            // saved its multiply on that arm's trips alone, and the extra
            // register cost spills elsewhere (html-rewriter +0.07%).
            // Under `PLIRON_IVSR_INV=1`, also drop power-of-two groups that
            // neither have a multi-term invariant base nor a 16-byte offset
            // pair (for `ldp`/`stp` pairing).
            let every_trip = |b: Block| back.iter().all(|&l| dt.block_dominates(b, l));
            let mut k = first_group;
            for g in first_group..groups.len() {
                let gr = &groups[g];
                let dom_ok = gr.uses.iter().any(|&(i, _)| func.layout.inst_block(i).is_some_and(|b| every_trip(b)));
                let pow2_ok = if !inv_on || !is_pow2(gr.stride) || gr.stride.unsigned_abs() >= pow2_min {
                    true
                } else if gr.inv.len() > 1 {
                    true
                } else {
                    gr.uses.iter().any(|&(_, k1)| {
                        gr.uses.iter().any(|&(_, k2)| k2.wrapping_sub(k1) == 16)
                    })
                };
                if dom_ok && pow2_ok {
                    groups.swap(k, g);
                    k += 1;
                }
            }
            groups.truncate(k);
        }
    }
    let mut n = 0;
    for g in groups {
        if n + g.uses.len() > MAX_REWRITES || !pliron_cfg::bisect("ivsr") {
            break;
        }
        tracing::debug!(target: "pliron::ivsr", "header {} iv {} inv {:?} stride {} step {} uses {} loop {}", g.header, g.iv, g.inv, g.stride, g.step, g.uses.len(), g.lsize);
        rewrite(func, &g);
        n += g.uses.len();
    }
    if n > 0 {
        an.invalidate(func);
    }
    n
}

fn rewrite(func: &mut Function, g: &Group) {
    let h = g.header;
    let iv_idx = func.dfg.block_params(h).iter().position(|&p| p == g.iv).expect("iv is a header param");
    let p = func.dfg.append_block_param(h, types::I64);
    // Every predecessor terminator passes the new argument.
    let preds: Vec<Inst> = {
        let mut v = Vec::new();
        for b in func.layout.blocks() {
            if let Some(t) = func.layout.last_inst(b) {
                if func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .any(|bc| bc.block(&func.dfg.value_lists) == h)
                {
                    v.push(t);
                }
            }
        }
        v
    };
    for t in preds {
        let n_dests = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables).len();
        for d in 0..n_dests {
            let bc = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[d];
            if bc.block(&func.dfg.value_lists) != h {
                continue;
            }
            let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(iv_idx) else {
                unreachable!("induction args are values")
            };
            let mut cur = FuncCursor::new(func).at_inst(t);
            // A back edge passes `iv + step`: the new value is `p + S*step`.
            // An entry edge: `base + S*a + k0`.
            let la = lin(cur.func, a, 0);
            let val = if la.t.len() == 1 && la.t[0] == (g.iv, 1) {
                cur.ins().iadd_imm_s(p, g.stride.wrapping_mul(g.step))
            } else {
                let mut acc: Option<Value> = None;
                for &(bv, bc) in &g.inv {
                    let term = if bc == 1 {
                        bv
                    } else if bc == -1 {
                        cur.ins().ineg(bv)
                    } else if bc >= 2 && (bc as u64).is_power_of_two() {
                        cur.ins().ishl_imm_s(bv, bc.trailing_zeros() as i64)
                    } else {
                        cur.ins().imul_imm_s(bv, bc)
                    };
                    acc = Some(match acc {
                        None => term,
                        Some(x) => cur.ins().iadd(x, term),
                    });
                }
                let base = acc.expect("non-empty inv");
                let m = cur.ins().imul_imm_s(a, g.stride);
                let m = if g.k0 != 0 { cur.ins().iadd_imm_s(m, g.k0) } else { m };
                cur.ins().iadd(base, m)
            };
            let dfg = &mut func.dfg;
            let bcm = &mut dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[d];
            bcm.append_argument(val, &mut dfg.value_lists);
        }
    }
    // The addresses.
    for &(inst, k) in &g.uses {
        let d = k.wrapping_sub(g.k0);
        if d == 0 {
            let r = func.dfg.first_result(inst);
            func.layout.remove_inst(inst);
            func.dfg.clear_results(inst);
            func.dfg.change_to_alias(r, p);
        } else {
            func.replace(inst).iadd_imm(p, d);
        }
    }
}

/// `PLIRON_IVSR=2`: apply the rewrite to a copy of `func`, compile both
/// versions for `isa`, and keep the copy when its frequency-weighted code
/// (`cranelift_codegen::pliron_cost_take`) is smaller by more than
/// `margin_pct` percent and the part that runs once per call is no larger.
/// Static frequencies do not know trip counts: lol_html's attribute
/// map-fold (one to three trips) looked 2.7% cheaper with the rewrite and
/// paid a callee save and the entry multiply per call (+0.008% executed);
/// brotli's per-position loop looked 0.5% cheaper and won 1.2%, its setup
/// in a preheader inside outer loops. Returns `(rewrites, cost before,
/// cost after, taken)` (`[total, once]` each), or `None` when the rewrite
/// changes nothing. The scratch compiles publish no FASTCC set (they run
/// outside `pliron_fastcc_begin`).
pub fn pick(func: &mut Function, isa: &dyn cranelift_codegen::isa::TargetIsa, margin_pct: f64) -> Option<(usize, Option<[f64; 2]>, Option<[f64; 2]>, bool)> {
    let mut alt = func.clone();
    let k = run(&mut alt, &mut Analysis::default());
    if k == 0 {
        return None;
    }
    let cost = |f: &Function| -> Option<[f64; 2]> {
        let mut c = cranelift_codegen::Context::for_function(f.clone());
        cranelift_codegen::pliron_cost_begin();
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.compile(isa, &mut cranelift_codegen::control::ControlPlane::default()).is_ok()
        }));
        cranelift_codegen::pliron_cost_end();
        let v = cranelift_codegen::pliron_cost_take();
        if matches!(ok, Ok(true)) { v } else { None }
    };
    let (a, b) = (cost(func), cost(&alt));
    // `PLIRON_IVSR_ONCESLACK=<units>` (opt-in experiment): the rewrite may
    // grow the run-once cost by this much when the frequency-weighted total
    // still wins by the margin. The hard `b[1] <= a[1]` rejects rewrites
    // whose only once-cost is a spill pair or the entry multiply while the
    // loop itself is much cheaper (brotli's HistogramPair compaction:
    // total 238.8 -> 206.9, once 22.4 -> 24.1).
    let slack = pliron_cfg::env_get("PLIRON_IVSR_ONCESLACK").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    // `PLIRON_IVSR_COSTNOISE=<units>` (default 0.5): do not let a
    // sub-instruction once-cost reject a rewrite whose weighted loop cost is
    // no worse. The total/once split separates the static-frequency model's
    // invented trip counts from work that really happens once per call. In
    // brotli's converted zopfli shape both costs grow by exactly the same
    // 0.283 — the loop component is unchanged and the whole penalty is a
    // fractional once cost — while the measured rewrite removes ~8 insns per
    // hot iteration. Keep the noise window small so the once-cost guard still
    // rejects the short loops whose entry multiply or callee save is a real
    // instruction or more.
    let noise = pliron_cfg::env_get("PLIRON_IVSR_COSTNOISE").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.5);
    let take = matches!((a, b), (Some(a), Some(b)) if cost_take(a, b, margin_pct, slack, noise));
    if take {
        *func = alt;
    }
    Some((k, a, b, take))
}

/// The `ivsr::pick` cost comparison. `a`/`b` are `[frequency-weighted,
/// run-at-most-once]` instruction costs before/after the rewrite. Normally
/// the weighted total must win by the margin while the once cost stays within
/// its slack. A second window accepts a sub-`noise` once-cost increase when
/// the weighted loop component (`total - once`) is no worse: below that
/// granularity the static frequency cost is noise, while the rewrite's
/// every-trip structural benefit is not represented in it.
#[doc(hidden)]
pub fn cost_take(a: [f64; 2], b: [f64; 2], margin_pct: f64, once_slack: f64, noise: f64) -> bool {
    let total_win = b[0] < a[0] * (1.0 - margin_pct / 100.0);
    let once = b[1] <= a[1] + once_slack;
    let loop_not_worse = b[0] - b[1] <= a[0] - a[1] + 1e-9;
    let once_noise = b[1] < a[1] + noise;
    (total_win && once) || (loop_not_worse && once_noise)
}
