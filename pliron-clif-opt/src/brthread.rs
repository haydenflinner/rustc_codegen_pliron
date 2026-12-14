//! Thread edges into a block that only re-tests a condition each edge
//! already decides (`PLIRON_BRTHREAD=1`, opt-in).
//!
//! lol_html's `tag_is_one_of!` is `name == Tag::A || name == Tag::B || ..`
//! over an enum (`LocalName::Hash(u64) | Bytes(..)`): every `==` tests the
//! variant before the payload, so after `loadfwd` merges the variant loads
//! the chain is
//!
//! ```text
//! block0:  brif v4, block2, block1         ; v4: variant is Hash
//! block2:  brif (payload == A), T, block1
//! block1:  brif v4, block7, block6         ; only the re-test
//! block7:  brif (payload == B), T, block6
//! block6:  brif v4, ...
//! ```
//!
//! `block1` has two predecessors and each decides `v4`: `block0`'s edge is
//! its false side, `block2` sits under `block0`'s true edge. Jump threading
//! (`jumpthread`) only reads edge arguments and `fold_dominated_conds` /
//! `celim` only fold a branch its own block's dominator decides, so the
//! re-tests stayed: 21 `cbz` per call of `is_void_element`, and a payload
//! reload per compare.
//!
//! Facts: a block whose single incoming edge is one side of `brif c` knows
//! `c` on entry; a block inherits its immediate dominator's facts (a linked
//! chain per block, so building them is linear). An edge `P -> B`, `B` a
//! block of only `brif c` with no parameters, retargets to the successor
//! `c` selects when `c` is known on the edge (the edge's own `brif` side, or
//! `P`'s facts), following chains of such blocks up to `MAX_HOPS`, each hop
//! adding the fact it used. Sound after retargeting: a new path into the
//! taken successor carries the value that successor's facts assume, and
//! passes `P`, which the old idom chain's facts held on.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

/// Blocks followed per edge.
const MAX_HOPS: usize = 32;
const MAX_HOPS_EQ: usize = 128;
/// Facts read per lookup (dominator depth walked).
const MAX_WALK: usize = 128;
/// Pure instructions permitted inside an equality/comparison re-test block.
const MAX_CAND_INSTS: usize = 6;

#[derive(Clone, Copy)]
enum FactKind {
    Cond(Value, bool),
    Eq(Value, u64),
    Ne(Value, u64),
    URange(Value, u64, u64),
}

/// A fact list node; `next` links to the rest of the chain.
#[derive(Clone, Copy)]
struct Fact {
    kind: FactKind,
    next: u32,
}
const NIL: u32 = u32::MAX;

struct Cand {
    term: Inst,
    cond: Option<Value>,
    cmp: Option<(Value, IntCC, u64, u32)>,
    has_escaped: bool,
}

fn mask64(v: u64, bits: u32) -> u64 {
    if bits >= 64 {
        v
    } else {
        v & ((1u64 << bits) - 1)
    }
}

fn sext64(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else {
        let s = 64 - bits;
        ((v << s) as i64) >> s
    }
}

fn eval_icmp(cc: IntCC, a: u64, b: u64, w: u32) -> bool {
    let (a, b) = (mask64(a, w), mask64(b, w));
    let (sa, sb) = (sext64(a, w), sext64(b, w));
    match cc {
        IntCC::Equal => a == b,
        IntCC::NotEqual => a != b,
        IntCC::SignedLessThan => sa < sb,
        IntCC::SignedGreaterThanOrEqual => sa >= sb,
        IntCC::SignedGreaterThan => sa > sb,
        IntCC::SignedLessThanOrEqual => sa <= sb,
        IntCC::UnsignedLessThan => a < b,
        IntCC::UnsignedGreaterThanOrEqual => a >= b,
        IntCC::UnsignedGreaterThan => a > b,
        IntCC::UnsignedLessThanOrEqual => a <= b,
    }
}

fn peel_single_pred_param(
    func: &Function,
    cfg: Option<&ControlFlowGraph>,
    mut v: Value,
) -> Value {
    let Some(cfg) = cfg else {
        return func.dfg.resolve_aliases(v);
    };
    for _ in 0..4 {
        v = func.dfg.resolve_aliases(v);
        let ValueDef::Param(blk, k) = func.dfg.value_def(v) else {
            return v;
        };
        let mut preds = cfg.pred_iter(blk);
        let (Some(pred), None) = (preds.next(), preds.next()) else {
            return v;
        };
        let mut found = None;
        for bc in func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if bc.block(&func.dfg.value_lists) == blk {
                if found.is_some() {
                    return v;
                }
                found = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value());
            }
        }
        let Some(nv) = found else {
            return v;
        };
        v = nv;
    }
    func.dfg.resolve_aliases(v)
}

fn any_iconst_imm(func: &Function, v: Value) -> Option<(Type, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some((func.dfg.value_type(v), imm.bits())),
        _ => None,
    }
}

fn const64(func: &Function, cfg: Option<&ControlFlowGraph>, v: Value) -> Option<u64> {
    let v = peel_single_pred_param(func, cfg, v);
    let i = func.dfg.value_def(v).inst()?;
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.bits() == 0 || ty.bits() > 64 {
        return None;
    }
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(mask64(imm.bits() as u64, ty.bits())),
        _ => None,
    }
}

fn parse_icmp_const(
    func: &Function,
    cfg: Option<&ControlFlowGraph>,
    c: Value,
) -> Option<(Value, IntCC, u64, u32)> {
    let c = func.dfg.resolve_aliases(c);
    let ci = func.dfg.value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [a0, a1],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let (a0, a1) = (func.dfg.resolve_aliases(a0), func.dfg.resolve_aliases(a1));
    let ty = func.dfg.value_type(a0);
    if !ty.is_int() || ty.bits() == 0 || ty.bits() > 64 {
        return None;
    }
    let w = ty.bits();
    match (const64(func, cfg, a0), const64(func, cfg, a1)) {
        (None, Some(k)) => Some((a0, cond, k, w)),
        (Some(k), None) => Some((a1, cond.swap_args(), k, w)),
        _ => None,
    }
}

fn defined_outside(func: &Function, b: Block, v: Value) -> bool {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => func.layout.inst_block(i) != Some(b),
        ValueDef::Param(pb, _) => pb != b,
        _ => false,
    }
}

fn val_dominates_inst(func: &Function, dt: &DominatorTree, v: Value, inst: Inst) -> bool {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => dt.try_dominates(i, inst, &func.layout),
        ValueDef::Param(b, _) => dt.try_dominates(b, inst, &func.layout),
        _ => false,
    }
}

fn pure_test_shape(func: &Function, b: Block) -> bool {
    if !func.dfg.block_params(b).is_empty() {
        return false;
    }
    let Some(t) = func.layout.last_inst(b) else {
        return false;
    };
    if !matches!(func.dfg.insts[t], InstructionData::Brif { .. }) {
        return false;
    }
    let mut count = 0usize;
    for i in func.layout.block_insts(b) {
        count += 1;
        if count > MAX_CAND_INSTS {
            return false;
        }
        if i != t && !matches!(func.dfg.insts[i].opcode(), Opcode::Iconst | Opcode::Icmp) {
            return false;
        }
    }
    true
}

/// Candidate re-test block:
/// - default: `brif c, t, f` alone with no params;
/// - `eq_on` (`PLIRON_BRTHREAD_EQ=1`): up to `MAX_CAND_INSTS` pure `iconst`/`icmp`
///   instructions whose results never escape `b` to other blocks (local `iconst`s
///   passed as `b`'s own outgoing branch args are rematerialized on retargeted edges),
///   ending in `brif` on an external condition or `icmp CC x, K` with `x` external.
fn is_own_param(func: &Function, b: Block, v: Value) -> bool {
    matches!(
        func.dfg.value_def(func.dfg.resolve_aliases(v)),
        ValueDef::Param(pb, _) if pb == b
    )
}

fn subst_val(func: &Function, v: Value, subst: &[(Value, BlockArg)]) -> Option<Value> {
    let rv = func.dfg.resolve_aliases(v);
    for &(p, rep) in subst.iter().rev() {
        if p == rv {
            return rep.as_value().map(|av| func.dfg.resolve_aliases(av));
        }
    }
    Some(rv)
}

fn subst_arg(func: &Function, v: Value, subst: &[(Value, BlockArg)]) -> BlockArg {
    let rv = func.dfg.resolve_aliases(v);
    for &(p, rep) in subst.iter().rev() {
        if p == rv {
            return rep;
        }
    }
    BlockArg::Value(v)
}

fn retest(
    func: &Function,
    cfg: &ControlFlowGraph,
    b: Block,
    eq_on: bool,
    param_on: bool,
    escaped_vals: Option<&FxHashSet<Value>>,
) -> Option<Cand> {
    let b_params = func.dfg.block_params(b);
    if !b_params.is_empty() && !(eq_on && param_on) {
        return None;
    }
    let t = func.layout.last_inst(b)?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    if blocks[0].block(&func.dfg.value_lists) == blocks[1].block(&func.dfg.value_lists) {
        return None;
    }
    let c = func.dfg.resolve_aliases(arg);
    if !eq_on {
        if func.layout.first_inst(b) != Some(t) {
            return None;
        }
        return Some(Cand {
            term: t,
            cond: Some(c),
            cmp: None,
            has_escaped: false,
        });
    }
    let escaped = escaped_vals?;
    let mut has_escaped = b_params
        .iter()
        .any(|&p| escaped.contains(&p) || escaped.contains(&func.dfg.resolve_aliases(p)));
    if has_escaped && !param_on {
        return None;
    }
    let mut count = 0usize;
    for i in func.layout.block_insts(b) {
        count += 1;
        if count > MAX_CAND_INSTS {
            return None;
        }
        if i == t {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        let pure_ok = matches!(op, Opcode::Iconst | Opcode::Icmp)
            || (param_on && matches!(op, Opcode::SymbolValue | Opcode::FuncAddr));
        if !pure_ok {
            return None;
        }
        for &r in func.dfg.inst_results(i) {
            if escaped.contains(&r) || escaped.contains(&func.dfg.resolve_aliases(r)) {
                if !param_on {
                    return None;
                }
                has_escaped = true;
            }
        }
    }
    if !param_on {
        for bc in &blocks {
            if !bc.args(&func.dfg.value_lists).all(|a| {
                matches!(a, BlockArg::Value(v)
                    if defined_outside(func, b, v) || any_iconst_imm(func, v).is_some())
            }) {
                return None;
            }
        }
    }
    let cond = (defined_outside(func, b, c) || (param_on && is_own_param(func, b, c))).then_some(c);
    let cmp = parse_icmp_const(func, Some(cfg), c)
        .filter(|&(x, _, _, _)| defined_outside(func, b, x) || (param_on && is_own_param(func, b, x)));
    if cond.is_none() && cmp.is_none() {
        return None;
    }
    Some(Cand {
        term: t,
        cond,
        cmp,
        has_escaped,
    })
}

fn push_edge_facts(
    func: &Function,
    cfg: &ControlFlowGraph,
    arg: Value,
    taken: bool,
    eq_on: bool,
    param_on: bool,
    mut push: impl FnMut(FactKind),
) {
    let c = func.dfg.resolve_aliases(arg);
    push(FactKind::Cond(c, taken));
    if !eq_on {
        return;
    }
    let Some((x, cc, k, w)) = parse_icmp_const(func, Some(cfg), c) else {
        return;
    };
    let k = mask64(k, w);
    let umax = mask64(u64::MAX, w);
    let eff = if taken { cc } else { cc.complement() };
    match eff {
        IntCC::Equal => push(FactKind::Eq(x, k)),
        IntCC::NotEqual => {
            push(FactKind::Ne(x, k));
            if param_on && umax > 0 {
                if k == 0 {
                    push(FactKind::URange(x, 1, umax));
                } else if k == umax {
                    push(FactKind::URange(x, 0, umax - 1));
                }
            }
        }
        IntCC::UnsignedLessThanOrEqual if k == 0 => push(FactKind::Eq(x, 0)),
        IntCC::UnsignedLessThan if k == 1 => push(FactKind::Eq(x, 0)),
        IntCC::UnsignedLessThan if param_on && k > 0 => push(FactKind::URange(x, 0, k - 1)),
        IntCC::UnsignedLessThanOrEqual if param_on => push(FactKind::URange(x, 0, k)),
        IntCC::UnsignedGreaterThanOrEqual if param_on => push(FactKind::URange(x, k, umax)),
        IntCC::UnsignedGreaterThan if param_on && k < umax => {
            push(FactKind::URange(x, k + 1, umax));
        }
        IntCC::SignedGreaterThanOrEqual if param_on && w >= 1 && sext64(k, w) >= 0 => {
            let sign_bit = 1u64 << (w - 1);
            push(FactKind::URange(x, k, sign_bit - 1));
        }
        IntCC::SignedGreaterThan
            if param_on
                && w >= 1
                && sext64(k, w) >= -1
                && sext64(k, w) < sext64((1u64 << (w - 1)) - 1, w) =>
        {
            let sign_bit = 1u64 << (w - 1);
            push(FactKind::URange(x, mask64(k.wrapping_add(1), w), sign_bit - 1));
        }
        IntCC::SignedLessThan
            if param_on
                && w >= 1
                && sext64(k, w) <= 0
                && sext64(k, w) > sext64(1u64 << (w - 1), w) =>
        {
            let sign_bit = 1u64 << (w - 1);
            push(FactKind::URange(x, sign_bit, mask64(k.wrapping_sub(1), w)));
        }
        IntCC::SignedLessThanOrEqual if param_on && w >= 1 && sext64(k, w) < 0 => {
            let sign_bit = 1u64 << (w - 1);
            push(FactKind::URange(x, sign_bit, k));
        }
        _ => {}
    }
}

fn decide_from_urange(lo: u64, hi: u64, cc: IntCC, k: u64, w: u32) -> Option<bool> {
    if lo > hi {
        return None;
    }
    let kt = mask64(k, w);
    if lo == hi {
        return Some(eval_icmp(cc, lo, kt, w));
    }
    match cc {
        IntCC::Equal => (kt < lo || kt > hi).then_some(false),
        IntCC::NotEqual => (kt < lo || kt > hi).then_some(true),
        IntCC::UnsignedLessThan
        | IntCC::UnsignedLessThanOrEqual
        | IntCC::UnsignedGreaterThan
        | IntCC::UnsignedGreaterThanOrEqual => {
            let a = eval_icmp(cc, lo, kt, w);
            let b = eval_icmp(cc, hi, kt, w);
            (a == b).then_some(a)
        }
        IntCC::SignedLessThan
        | IntCC::SignedLessThanOrEqual
        | IntCC::SignedGreaterThan
        | IntCC::SignedGreaterThanOrEqual
            if w >= 1 =>
        {
            let sign_bit = 1u64 << (w - 1);
            if ((lo ^ hi) & sign_bit) == 0 {
                let a = eval_icmp(cc, lo, kt, w);
                let b = eval_icmp(cc, hi, kt, w);
                (a == b).then_some(a)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn lookup_cond_fact(c: Value, extra: &[FactKind], facts: &[Fact], at: u32) -> Option<bool> {
    for fk in extra.iter().rev() {
        if let FactKind::Cond(c2, val) = *fk
            && c2 == c
        {
            return Some(val);
        }
    }
    let mut cur = at;
    let mut n = 0;
    while cur != NIL && n < MAX_WALK {
        let f = facts[cur as usize];
        if let FactKind::Cond(c2, val) = f.kind
            && c2 == c
        {
            return Some(val);
        }
        cur = f.next;
        n += 1;
    }
    None
}

fn lookup_cmp_fact(
    x: Value,
    cc: IntCC,
    k: u64,
    w: u32,
    extra: &[FactKind],
    facts: &[Fact],
    at: u32,
    param_on: bool,
) -> Option<bool> {
    let kt = mask64(k, w);
    let mut lo = 0u64;
    let mut hi = mask64(u64::MAX, w);
    let mut has_range = false;
    let mut ne_buf = [0u64; 4];
    let mut ne_len = 0usize;

    let mut observe = |fk: FactKind| -> Option<bool> {
        match fk {
            FactKind::Eq(x2, k_known) if x2 == x => {
                return Some(eval_icmp(cc, k_known, kt, w));
            }
            FactKind::Ne(x2, k_ne) if x2 == x => {
                let k_ne = mask64(k_ne, w);
                if k_ne == kt && matches!(cc, IntCC::Equal | IntCC::NotEqual) {
                    return Some(cc == IntCC::NotEqual);
                }
                if param_on && ne_len < ne_buf.len() {
                    ne_buf[ne_len] = k_ne;
                    ne_len += 1;
                }
            }
            FactKind::URange(x2, l2, h2) if param_on && x2 == x => {
                lo = lo.max(l2);
                hi = hi.min(h2);
                has_range = true;
            }
            _ => {}
        }
        None
    };

    for &fk in extra.iter().rev() {
        if let Some(res) = observe(fk) {
            return Some(res);
        }
    }
    let mut cur = at;
    let mut n = 0;
    while cur != NIL && n < MAX_WALK {
        let f = facts[cur as usize];
        if let Some(res) = observe(f.kind) {
            return Some(res);
        }
        cur = f.next;
        n += 1;
    }
    if param_on && has_range && lo <= hi {
        if ne_len > 0 {
            loop {
                let mut trimmed = false;
                for &kn in &ne_buf[..ne_len] {
                    if kn == lo && lo < hi {
                        lo += 1;
                        trimmed = true;
                    }
                    if kn == hi && lo < hi {
                        hi -= 1;
                        trimmed = true;
                    }
                }
                if !trimmed {
                    break;
                }
            }
        }
        return decide_from_urange(lo, hi, cc, kt, w);
    }
    None
}

fn decide_cand(
    func: &Function,
    cfg: &ControlFlowGraph,
    cand: &Cand,
    subst: &[(Value, BlockArg)],
    extra: &[FactKind],
    facts: &[Fact],
    at: u32,
    eq_on: bool,
    param_on: bool,
) -> Option<bool> {
    if let Some(c) = cand.cond
        && let Some(ce) = subst_val(func, c, subst)
    {
        if param_on
            && ce != func.dfg.resolve_aliases(c)
            && let Some(k_act) = const64(func, Some(cfg), ce)
        {
            return Some(k_act != 0);
        }
        if let Some(v) = lookup_cond_fact(ce, extra, facts, at) {
            return Some(v);
        }
    }
    if !eq_on {
        return None;
    }
    if let Some((x, cc, k, w)) = cand.cmp
        && let Some(xe) = subst_val(func, x, subst)
    {
        if param_on
            && xe != func.dfg.resolve_aliases(x)
            && let Some(k_act) = const64(func, Some(cfg), xe)
        {
            return Some(eval_icmp(cc, k_act, k, w));
        }
        if let Some(v) = lookup_cmp_fact(xe, cc, k, w, extra, facts, at, param_on) {
            return Some(v);
        }
    }
    None
}

pub fn run(func: &mut Function, cfg: &ControlFlowGraph, dt: &DominatorTree) -> usize {
    run_with_full(
        func,
        cfg,
        dt,
        pliron_cfg::env_is("PLIRON_BRTHREAD_EQ", "1"),
        pliron_cfg::env_is("PLIRON_BRTHREAD_PARAM", "1"),
    )
}

pub fn run_with_opts(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    eq_on: bool,
) -> usize {
    run_with_full(func, cfg, dt, eq_on, false)
}

pub fn run_with_full(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    eq_on: bool,
    param_on: bool,
) -> usize {
    // GVN/LCSE shares `c = icmp CC x, K` across duplicate-constant blocks in a
    // daisy chain (`block11` defines `v55 = icmp eq len, 5`; `block23` does
    // `brif v55`), making `v55` escape `block11` so `block11` could not be
    // bypassed. Clone `iconst K; icmp CC x, K` locally before any `brif` that
    // borrows `c` from another pure test block (`x` dominates `ci`, which
    // dominates the borrowing `brif`, so `x` dominates the clone site).
    if eq_on {
        let mut unshare: Vec<(Inst, Value, IntCC, u64, u32)> = Vec::new();
        for ub in func.layout.blocks() {
            let Some(ut) = func.layout.last_inst(ub) else {
                continue;
            };
            let InstructionData::Brif { arg, .. } = func.dfg.insts[ut] else {
                continue;
            };
            let c = func.dfg.resolve_aliases(arg);
            let Some(ci) = func.dfg.value_def(c).inst() else {
                continue;
            };
            let Some(db) = func.layout.inst_block(ci) else {
                continue;
            };
            if db == ub || !pure_test_shape(func, db) {
                continue;
            }
            if let Some((x, cc, k, w)) = parse_icmp_const(func, Some(cfg), c)
                && defined_outside(func, db, x)
            {
                unshare.push((ut, x, cc, k, w));
            }
        }
        for (ut, x, cc, k, w) in unshare {
            let x_ty = func.dfg.value_type(x);
            let imm = mask64(k, w) as i64;
            let mut pos = FuncCursor::new(&mut *func).at_inst(ut);
            let kv = pos.ins().iconst(x_ty, imm);
            let nc = pos.ins().icmp(cc, x, kv);
            if let InstructionData::Brif { arg, .. } = &mut pos.func.dfg.insts[ut] {
                *arg = nc;
            }
        }
    }

    let escaped_vals: Option<FxHashSet<Value>> = eq_on.then(|| {
        let mut esc = FxHashSet::default();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(i) {
                    let rv = func.dfg.resolve_aliases(v);
                    match func.dfg.value_def(rv) {
                        ValueDef::Result(di, _) if func.layout.inst_block(di) != Some(b) => {
                            esc.insert(rv);
                        }
                        ValueDef::Param(pb, _) if pb != b => {
                            esc.insert(rv);
                        }
                        _ => {}
                    }
                }
            }
        }
        esc
    });

    // Candidates first: nothing to do in most functions.
    let mut cands: FxHashMap<Block, Cand> = FxHashMap::default();
    for b in func.layout.blocks() {
        if let Some(r) = retest(func, cfg, b, eq_on, param_on, escaped_vals.as_ref()) {
            cands.insert(b, r);
        }
    }
    if cands.is_empty() {
        return 0;
    }
    // Facts per block, in dominator-tree preorder (an idom's chain exists
    // before its children's).
    let mut facts: Vec<Fact> = Vec::new();
    let mut head: FxHashMap<Block, u32> = FxHashMap::default();
    for &b in dt.cfg_rpo() {
        let inherit = dt.idom(b).and_then(|i| head.get(&i).copied()).unwrap_or(NIL);
        let mut h = inherit;
        // A single incoming edge that is one side of a `brif`.
        let mut preds = cfg.pred_iter(b);
        if let (Some(p), None) = (preds.next(), preds.next())
            && let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[p.inst]
        {
            let (t, f) = (
                blocks[0].block(&func.dfg.value_lists),
                blocks[1].block(&func.dfg.value_lists),
            );
            if t != f {
                push_edge_facts(func, cfg, arg, t == b, eq_on, param_on, |kind| {
                    facts.push(Fact { kind, next: h });
                    h = (facts.len() - 1) as u32;
                });
            }
        }
        head.insert(b, h);
    }
    let max_hops = if eq_on { MAX_HOPS_EQ } else { MAX_HOPS };
    let mut n = 0;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for p in blocks {
        let Some(term) = func.layout.last_inst(p) else { continue };
        let at = head.get(&p).copied().unwrap_or(NIL);
        let nd = func.dfg.insts[term]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .len();
        let own_brif = match func.dfg.insts[term] {
            InstructionData::Brif { arg, .. } => Some(arg),
            _ => None,
        };
        for d in 0..nd {
            let bc = func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[d];
            let orig_tgt = bc.block(&func.dfg.value_lists);
            if !cands.contains_key(&orig_tgt) {
                continue;
            }
            let orig_args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            let mut tgt = orig_tgt;
            let mut cur_args: Vec<BlockArg> = orig_args.clone();
            let mut subst: Vec<(Value, BlockArg)> = Vec::new();
            if param_on && cur_args.len() == func.dfg.block_params(tgt).len() {
                for (&bp, &ba) in func.dfg.block_params(tgt).iter().zip(&cur_args) {
                    subst.push((func.dfg.resolve_aliases(bp), ba));
                }
            }
            // Facts gathered along the hops (on top of `at`).
            let mut extra: Vec<FactKind> = Vec::new();
            if let Some(arg) = own_brif {
                push_edge_facts(func, cfg, arg, d == 0, eq_on, param_on, |fk| extra.push(fk));
            }
            let mut visited: Vec<Block> = vec![p];
            let mut escaped_hops: Vec<Block> = Vec::new();
            let mut best: Option<(Block, Vec<BlockArg>)> = None;
            let mut hops = 0;
            while let Some(cand) = cands.get(&tgt) {
                if hops >= max_hops
                    || visited.contains(&tgt)
                    || cur_args.len() != func.dfg.block_params(tgt).len()
                {
                    break;
                }
                if param_on
                    && (!func.dfg.block_params(tgt).is_empty() || cand.has_escaped)
                    && dt.block_dominates(tgt, p)
                {
                    break;
                }
                let Some(v) = decide_cand(
                    func, cfg, cand, &subst, &extra, &facts, at, eq_on, param_on,
                ) else {
                    break;
                };
                let InstructionData::Brif { arg, blocks: tb, .. } = func.dfg.insts[cand.term] else {
                    unreachable!()
                };
                let next = tb[if v { 0 } else { 1 }];
                let ok_arm = next.args(&func.dfg.value_lists).all(|a| {
                    matches!(a, BlockArg::Value(av) if {
                        let rv = func.dfg.resolve_aliases(av);
                        defined_outside(func, tgt, rv)
                            || any_iconst_imm(func, rv).is_some()
                            || (param_on && is_own_param(func, tgt, rv))
                    })
                });
                if !ok_arm {
                    break;
                }
                if cand.has_escaped {
                    escaped_hops.push(tgt);
                }
                visited.push(tgt);
                if param_on
                    && let Some(arg_eff) = subst_val(func, arg, &subst)
                    && arg_eff != func.dfg.resolve_aliases(arg)
                {
                    push_edge_facts(func, cfg, arg_eff, v, eq_on, param_on, |fk| extra.push(fk));
                }
                push_edge_facts(func, cfg, arg, v, eq_on, param_on, |fk| extra.push(fk));
                let next_tgt = next.block(&func.dfg.value_lists);
                let next_args: Vec<BlockArg> = next
                    .args(&func.dfg.value_lists)
                    .map(|a| match a {
                        BlockArg::Value(av) if param_on => subst_arg(func, av, &subst),
                        _ => a,
                    })
                    .collect();
                tgt = next_tgt;
                cur_args = next_args;
                hops += 1;
                if param_on
                    && cands.contains_key(&tgt)
                    && cur_args.len() == func.dfg.block_params(tgt).len()
                {
                    for (&bp, &ba) in func.dfg.block_params(tgt).iter().zip(&cur_args) {
                        subst.push((func.dfg.resolve_aliases(bp), ba));
                    }
                }
                let esc_ok = escaped_hops
                    .iter()
                    .all(|&bj| tgt != bj && dt.block_dominates(tgt, bj));
                if esc_ok
                    && !(tgt == orig_tgt && cur_args == orig_args)
                    && cur_args.iter().all(|a| {
                        matches!(a, BlockArg::Value(val)
                            if val_dominates_inst(func, dt, *val, term)
                                || (eq_on && any_iconst_imm(func, *val).is_some()))
                    })
                {
                    best = Some((tgt, cur_args.clone()));
                }
            }
            let Some((best_tgt, raw_args)) = best else {
                continue;
            };
            if !pliron_cfg::bisect("brthread") {
                continue;
            }
            let mut final_args = Vec::with_capacity(raw_args.len());
            for a in raw_args {
                let BlockArg::Value(v) = a else {
                    unreachable!()
                };
                if val_dominates_inst(func, dt, v, term) {
                    final_args.push(BlockArg::Value(v));
                } else {
                    let (ty, raw_imm) = any_iconst_imm(func, v).unwrap();
                    let nv = FuncCursor::new(&mut *func)
                        .at_inst(term)
                        .ins()
                        .iconst(ty, raw_imm);
                    final_args.push(BlockArg::Value(nv));
                }
            }
            let dfg = &mut func.dfg;
            let nb =
                cranelift_codegen::ir::BlockCall::new(best_tgt, final_args, &mut dfg.value_lists);
            dfg.insts[term].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[d] = nb;
            n += 1;
        }
    }
    if n > 0 {
        crate::jumpthread::remove_unreachable_blocks(func);
    }
    n
}
