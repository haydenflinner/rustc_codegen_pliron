//! instcombine over integer ops. Default: a worklist peephole — a union-find
//! over SSA values plus constant propagation covering the same identities the
//! old `egg` equality-saturation pass did (operands canonicalize through
//! folded chains, so e.g. `sub (add x y) y` still folds to `x`). Constants
//! come from `st.consts`; a result is replaced when its canonical form is a
//! constant or another value that transitively was an operand of it (and so
//! dominates it). `PLIRON_INSTCOMBINE=egg` runs the e-graph version for A/B,
//! `=0` disables the pass.

use egg::{
    Analysis, Applier, DidMerge, EGraph, Id, Language, PatternAst, Rewrite, Runner, Subst, Symbol,
    Var, define_language, rewrite as rw,
};
use pliron::{
    context::{Context, Ptr},
    linked_list::ContainsLinkedList,
    op::Op,
    operation::Operation,
    r#type::Typed,
    value::Value,
};
use pliron_llvm::{
    attributes::{ICmpPredicateAttr as P, IntegerOverflowFlagsAttr},
    op_interfaces::{BinArithOp, IntBinArithOpWithOverflowFlag},
    ops::*,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::opt_body;
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cst(u128, u32);

impl std::fmt::Display for Cst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}i{}", self.0, self.1)
    }
}
impl std::str::FromStr for Cst {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        let (b, w) = s.split_once('i').ok_or(())?;
        Ok(Cst(b.parse().map_err(|_| ())?, w.parse().map_err(|_| ())?))
    }
}

define_language! {
    pub enum IC {
        "add" = Add([Id; 2]),
        "sub" = Sub([Id; 2]),
        "mul" = Mul([Id; 2]),
        "and" = And([Id; 2]),
        "or" = Or([Id; 2]),
        "xor" = Xor([Id; 2]),
        "shl" = Shl([Id; 2]),
        "lshr" = LShr([Id; 2]),
        "ashr" = AShr([Id; 2]),
        "eq" = Eq([Id; 2]),
        "ne" = Ne([Id; 2]),
        "ult" = Ult([Id; 2]),
        "ule" = Ule([Id; 2]),
        "slt" = Slt([Id; 2]),
        "sle" = Sle([Id; 2]),
        "select" = Select([Id; 3]),
        Const(Cst),
        Leaf(Symbol),
    }
}

fn mask(b: u128, w: u32) -> u128 {
    if w >= 128 { b } else { b & ((1u128 << w) - 1) }
}
fn sext(b: u128, w: u32) -> i128 {
    if w >= 128 {
        b as i128
    } else {
        ((b << (128 - w)) as i128) >> (128 - w)
    }
}

/// Class data: bit width and, if known, the constant value.
#[derive(Default)]
pub struct Fold {
    widths: FxHashMap<Symbol, u32>,
}

impl Analysis<IC> for Fold {
    type Data = (u32, Option<u128>);

    fn make(eg: &mut EGraph<IC, Self>, n: &IC) -> Self::Data {
        let d = |i: &Id| eg[*i].data;
        let bin = |a: &Id, b: &Id, f: &dyn Fn(u128, u128, u32) -> u128| {
            let ((w, x), (_, y)) = (d(a), d(b));
            (w, x.zip(y).map(|(x, y)| mask(f(x, y, w), w)))
        };
        let cmp = |a: &Id, b: &Id, f: &dyn Fn(u128, u128, u32) -> bool| {
            let ((w, x), (_, y)) = (d(a), d(b));
            (1, x.zip(y).map(|(x, y)| f(x, y, w) as u128))
        };
        match n {
            IC::Const(c) => (c.1, Some(mask(c.0, c.1))),
            IC::Leaf(s) => (eg.analysis.widths[s], None),
            IC::Add([a, b]) => bin(a, b, &|x, y, _| x.wrapping_add(y)),
            IC::Sub([a, b]) => bin(a, b, &|x, y, _| x.wrapping_sub(y)),
            IC::Mul([a, b]) => bin(a, b, &|x, y, _| x.wrapping_mul(y)),
            IC::And([a, b]) => bin(a, b, &|x, y, _| x & y),
            IC::Or([a, b]) => bin(a, b, &|x, y, _| x | y),
            IC::Xor([a, b]) => bin(a, b, &|x, y, _| x ^ y),
            // Out-of-range shifts are poison in LLVM; mask like the Cranelift lowering.
            IC::Shl([a, b]) => bin(a, b, &|x, y, w| x << (y % w as u128)),
            IC::LShr([a, b]) => bin(a, b, &|x, y, w| x >> (y % w as u128)),
            IC::AShr([a, b]) => bin(a, b, &|x, y, w| (sext(x, w) >> (y % w as u128)) as u128),
            IC::Eq([a, b]) => cmp(a, b, &|x, y, _| x == y),
            IC::Ne([a, b]) => cmp(a, b, &|x, y, _| x != y),
            IC::Ult([a, b]) => cmp(a, b, &|x, y, _| x < y),
            IC::Ule([a, b]) => cmp(a, b, &|x, y, _| x <= y),
            IC::Slt([a, b]) => cmp(a, b, &|x, y, w| sext(x, w) < sext(y, w)),
            IC::Sle([a, b]) => cmp(a, b, &|x, y, w| sext(x, w) <= sext(y, w)),
            IC::Select([c, x, y]) => {
                let (w, xv) = d(x);
                let yv = d(y).1;
                match d(c).1 {
                    Some(0) => (w, yv),
                    Some(_) => (w, xv),
                    None => (w, xv.filter(|_| xv == yv)),
                }
            }
        }
    }

    fn merge(&mut self, a: &mut Self::Data, b: Self::Data) -> DidMerge {
        egg::merge_option(&mut a.1, b.1, |x, y| {
            debug_assert_eq!(*x, y);
            DidMerge(false, false)
        })
    }

    fn modify(eg: &mut EGraph<IC, Self>, id: Id) {
        if let (w, Some(c)) = eg[id].data {
            let k = eg.add(IC::Const(Cst(c, w)));
            eg.union(id, k);
            eg[id].nodes.retain(|n| n.is_leaf());
        }
    }
}

/// Applier that adds the constant `f(width of ?x)`.
struct ConstOf(Var, fn(u32) -> u128);
impl Applier<IC, Fold> for ConstOf {
    fn apply_one(
        &self,
        eg: &mut EGraph<IC, Fold>,
        eclass: Id,
        subst: &Subst,
        _: Option<&PatternAst<IC>>,
        _: Symbol,
    ) -> Vec<Id> {
        let w = eg[subst[self.0]].data.0;
        let k = eg.add(IC::Const(Cst(mask((self.1)(w), w), w)));
        if eg.union(eclass, k) {
            vec![eclass]
        } else {
            vec![]
        }
    }
}

fn is_const(
    v: &str,
    f: fn(u128, u32) -> bool,
) -> impl Fn(&mut EGraph<IC, Fold>, Id, &Subst) -> bool {
    let v: Var = v.parse().unwrap();
    move |eg, _, s| matches!(eg[s[v]].data, (w, Some(c)) if f(c, w))
}

fn rules() -> Vec<Rewrite<IC, Fold>> {
    let x: Var = "?x".parse().unwrap();
    let zero = |c: u128, _| c == 0;
    let one = |c: u128, _| c == 1;
    let ones = |c: u128, w| c == mask(!0, w);
    vec![
        rw!("add-comm"; "(add ?a ?b)" => "(add ?b ?a)"),
        rw!("mul-comm"; "(mul ?a ?b)" => "(mul ?b ?a)"),
        rw!("and-comm"; "(and ?a ?b)" => "(and ?b ?a)"),
        rw!("or-comm"; "(or ?a ?b)" => "(or ?b ?a)"),
        rw!("xor-comm"; "(xor ?a ?b)" => "(xor ?b ?a)"),
        rw!("eq-comm"; "(eq ?a ?b)" => "(eq ?b ?a)"),
        rw!("ne-comm"; "(ne ?a ?b)" => "(ne ?b ?a)"),
        rw!("add-assoc"; "(add (add ?a ?b) ?c)" => "(add ?a (add ?b ?c))"),
        rw!("and-assoc"; "(and (and ?a ?b) ?c)" => "(and ?a (and ?b ?c))"),
        rw!("or-assoc"; "(or (or ?a ?b) ?c)" => "(or ?a (or ?b ?c))"),
        rw!("add-0"; "(add ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("sub-0"; "(sub ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("sub-add"; "(sub (add ?x ?y) ?y)" => "?x"),
        rw!("add-sub"; "(add (sub ?x ?y) ?y)" => "?x"),
        rw!("mul-1"; "(mul ?x ?z)" => "?x" if is_const("?z", one)),
        rw!("and-ones"; "(and ?x ?z)" => "?x" if is_const("?z", ones)),
        rw!("and-self"; "(and ?x ?x)" => "?x"),
        rw!("or-0"; "(or ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("or-self"; "(or ?x ?x)" => "?x"),
        rw!("xor-0"; "(xor ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("xor-xor"; "(xor (xor ?x ?y) ?y)" => "?x"),
        rw!("shl-0"; "(shl ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("lshr-0"; "(lshr ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("ashr-0"; "(ashr ?x ?z)" => "?x" if is_const("?z", zero)),
        rw!("sel-same"; "(select ?c ?x ?x)" => "?x"),
        rw!("sel-not"; "(select (xor ?c ?t) ?x ?y)" => "(select ?c ?y ?x)" if is_const("?t", one)),
        rw!("ne-0-i1"; "(ne ?b ?z)" => "?b" if is_const("?z", zero) if |eg: &mut EGraph<IC, Fold>, _, s: &Subst| eg[s["?b".parse().unwrap()]].data.0 == 1),
        rw!("sub-self"; "(sub ?x ?x)" => { ConstOf(x, |_| 0) }),
        rw!("xor-self"; "(xor ?x ?x)" => { ConstOf(x, |_| 0) }),
        rw!("eq-self"; "(eq ?x ?x)" => { ConstOf(x, |_| 1) }),
        rw!("ule-self"; "(ule ?x ?x)" => { ConstOf(x, |_| 1) }),
        rw!("sle-self"; "(sle ?x ?x)" => { ConstOf(x, |_| 1) }),
        rw!("ne-self"; "(ne ?x ?x)" => { ConstOf(x, |_| 0) }),
        rw!("ult-self"; "(ult ?x ?x)" => { ConstOf(x, |_| 0) }),
        rw!("slt-self"; "(slt ?x ?x)" => { ConstOf(x, |_| 0) }),
        rw!("ult-0"; "(ult ?x ?z)" => { ConstOf(x, |_| 0) } if is_const("?z", zero)),
    ]
}

fn node(ctx: &Context, op: Ptr<Operation>, a: &[Id]) -> Option<IC> {
    macro_rules! is {
        ($t:ty) => {
            Operation::is_op::<$t>(op, ctx)
        };
    }
    let b2 = || [a[0], a[1]];
    Some(if is!(AddOp) {
        IC::Add(b2())
    } else if is!(SubOp) {
        IC::Sub(b2())
    } else if is!(MulOp) {
        IC::Mul(b2())
    } else if is!(AndOp) {
        IC::And(b2())
    } else if is!(OrOp) {
        IC::Or(b2())
    } else if is!(XorOp) {
        IC::Xor(b2())
    } else if is!(ShlOp) {
        IC::Shl(b2())
    } else if is!(LShrOp) {
        IC::LShr(b2())
    } else if is!(AShrOp) {
        IC::AShr(b2())
    } else if is!(SelectOp) {
        IC::Select([a[0], a[1], a[2]])
    } else if let Some(c) = Operation::get_op::<ICmpOp>(op, ctx) {
        let (x, y) = (a[0], a[1]);
        match c.predicate(ctx) {
            P::EQ => IC::Eq([x, y]),
            P::NE => IC::Ne([x, y]),
            P::ULT => IC::Ult([x, y]),
            P::ULE => IC::Ule([x, y]),
            P::UGT => IC::Ult([y, x]),
            P::UGE => IC::Ule([y, x]),
            P::SLT => IC::Slt([x, y]),
            P::SLE => IC::Sle([x, y]),
            P::SGT => IC::Slt([y, x]),
            P::SGE => IC::Sle([y, x]),
        }
    } else {
        return None;
    })
}

fn int_width(ctx: &Context, v: Value) -> Option<u32> {
    match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    }
}

const MAX_OPS: usize = 20_000;

fn run_fn_egg(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> (usize, usize) {
    let mut eg: EGraph<IC, Fold> = EGraph::new(Fold::default());
    let mut ids: FxHashMap<Value, Id> = FxHashMap::default();
    let mut leaves: FxHashMap<Symbol, Value> = FxHashMap::default();
    let mut roots: Vec<(Ptr<Operation>, Value, Id)> = Vec::new();
    let blocks: Vec<_> = f.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx).collect();
    let mut nops = 0;
    for b in blocks {
        let ops: Vec<_> = b.deref(ctx).iter(ctx).collect();
        for op in ops {
            nops += 1;
            if nops > MAX_OPS || op.deref(ctx).get_num_results() != 1 {
                continue;
            }
            let r = op.deref(ctx).get_result(ctx, 0);
            if int_width(ctx, r).is_none() {
                continue;
            }
            let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            let mut a = Vec::with_capacity(opnds.len());
            for &v in &opnds {
                let id = if let Some(&id) = ids.get(&v) {
                    id
                } else if let Some(vw) = int_width(ctx, v) {
                    let id = match st.consts.get(v) {
                        Some(ConstVal::Bits(c)) => eg.add(IC::Const(Cst(*c, vw))),
                        Some(ConstVal::Zero) => eg.add(IC::Const(Cst(0, vw))),
                        _ => {
                            let s = Symbol::from(format!("v{}", leaves.len()));
                            eg.analysis.widths.insert(s, vw);
                            leaves.insert(s, v);
                            eg.add(IC::Leaf(s))
                        }
                    };
                    ids.insert(v, id);
                    id
                } else {
                    break;
                };
                a.push(id);
            }
            if a.len() != opnds.len() {
                continue;
            }
            let Some(n) = node(ctx, op, &a) else { continue };
            let id = eg.add(n);
            ids.insert(r, id);
            roots.push((op, r, id));
        }
    }
    if roots.is_empty() {
        return (0, 0);
    }
    let runner = Runner::default()
        .with_egraph(eg)
        .with_iter_limit(6)
        .with_node_limit(20 * roots.len() + 1000)
        .with_time_limit(std::time::Duration::from_millis(200))
        .run(&rules());
    let eg = runner.egraph;
    let (mut nc, mut nv) = (0, 0);
    for (op, r, id) in roots {
        let class = &eg[eg.find(id)];
        if !r.is_used(ctx) {
            continue;
        }
        let new = if let (_, Some(c)) = class.data {
            nc += 1;
            let ty = r.get_type(ctx);
            let k = UndefOp::new(ctx, ty).get_operation();
            let kv = k.deref(ctx).get_result(ctx, 0);
            st.consts.insert(
                kv,
                if c == 0 {
                    ConstVal::Zero
                } else {
                    ConstVal::Bits(c)
                },
            );
            kv
        } else {
            let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            let Some(v) = class
                .nodes
                .iter()
                .find_map(|n| match n {
                    IC::Leaf(s) => Some(leaves[s]).filter(|v| opnds.contains(v)),
                    _ => None,
                })
                .or_else(|| {
                    opnds
                        .iter()
                        .copied()
                        .find(|o| ids.get(o).is_some_and(|&i| eg.find(i) == class.id))
                })
            else {
                continue;
            };
            nv += 1;
            v
        };
        r.replace_all_uses_with(ctx, &new);
    }
    (nc, nv)
}

// r[impl iropt.instcombine]
/// One function's instcombine (the module pass's per-function body,
/// without the egg variant): the inliner's callee simplification.
pub fn run_one(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    let (c, v) = run_fn(ctx, st, f);
    let mut tot = c + v + fold_divmul(ctx, st, f);
    if crate::env_is("PLIRON_NICHE_DISCR", "1") {
        tot += fold_niche_discr(ctx, st, f);
    }
    tot
}

pub fn run(ctx: &mut Context, st: &mut State) {
    let egg = crate::env_get("PLIRON_INSTCOMBINE").as_deref() == Some("egg");
    let niche_on = crate::env_is("PLIRON_NICHE_DISCR", "1");
    let (mut nc, mut nv) = (0, 0);
    let funcs: Vec<_> = st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| opt_body(ctx, st, f))
        .collect();
    for f in funcs {
        let (c, v) = if egg {
            run_fn_egg(ctx, st, f)
        } else {
            run_fn(ctx, st, f)
        };
        nc += c;
        nv += v;
        // After the worklist: divisor-shaped const exprs (`7u128.max(1)`
        // arrives as icmp+select) have folded to literals `canon_eq` can
        // match against the multiply's operand.
        nv += fold_divmul(ctx, st, f);
        if niche_on {
            nv += fold_niche_discr(ctx, st, f);
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "instcombine {}: {nc} values folded to constants, {nv} to an operand",
                st.cgu
            )
        };
    }
}

/// `(x / d) * d` → `x - x % d`, LLVM InstCombine's truncating-division
/// identity — `q*d` is always exactly `x - r`, so a multiply that rebuilds
/// the quotient's product is paying for a division only to undo it. The
/// win is outsized on i128, where the quotient is a ~30-inst expansion and
/// the remainder folds at the limb level. The mul is rewritten even when
/// the quotient feeds other uses; a div that loses its last use is erased.
fn fold_divmul(ctx: &mut Context, st: &State, f: Ptr<Operation>) -> usize {
    let mut hits: Vec<(Ptr<Operation>, Value, Value, bool, Ptr<Operation>)> = Vec::new();
    for b in f.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
        for op in b.deref(ctx).iter(ctx) {
            if !Operation::is_op::<MulOp>(op, ctx) {
                continue;
            }
            if int_width(ctx, op.deref(ctx).get_result(ctx, 0)).is_none() {
                continue;
            }
            let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            for i in 0..2 {
                let Some(dop) = opnds[i].defining_op() else {
                    continue;
                };
                let signed = Operation::is_op::<SDivOp>(dop, ctx);
                if !signed && !Operation::is_op::<UDivOp>(dop, ctx) {
                    continue;
                }
                let dopnds: Vec<Value> = dop.deref(ctx).operands(ctx).collect();
                // Constants are per-use `undef` values, so two `7`s only
                // match through `st.consts`, not `Value` identity.
                if canon_eq(st, dopnds[1], opnds[1 - i]) {
                    hits.push((op, dopnds[0], dopnds[1], signed, dop));
                    break;
                }
            }
        }
    }
    // One `rem` per div shared by all the matching muls; it is placed
    // right after the div so it dominates every `sub` minted below —
    // the muls can sit in sibling blocks, where a `rem` tied to the
    // first mul's position would not dominate the rest. A quotient that
    // loses its last use gets erased with the mul.
    let mut rems: FxHashMap<Ptr<Operation>, Value> = FxHashMap::default();
    let mut divs: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    for (op, x, d, signed, dop) in &hits {
        let rem = *rems.entry(*dop).or_insert_with(|| {
            let rop = if *signed {
                SRemOp::new(ctx, *x, *d).get_operation()
            } else {
                URemOp::new(ctx, *x, *d).get_operation()
            };
            rop.insert_after(ctx, *dop);
            rop.deref(ctx).get_result(ctx, 0)
        });
        let sub = SubOp::new_with_overflow_flag(
            ctx,
            *x,
            rem,
            IntegerOverflowFlagsAttr::default(),
        )
        .get_operation();
        sub.insert_before(ctx, *op);
        let sub_r = sub.deref(ctx).get_result(ctx, 0);
        let r = op.deref(ctx).get_result(ctx, 0);
        r.replace_all_uses_with(ctx, &sub_r);
        Operation::erase(*op, ctx);
        divs.insert(*dop);
    }
    for dop in divs {
        if !dop.deref(ctx).get_result(ctx, 0).is_used(ctx) {
            Operation::erase(dop, ctx);
        }
    }
    hits.len()
}

fn const_u128(st: &State, v: Value, w: u32) -> Option<u128> {
    match st.consts.get(v)? {
        ConstVal::Bits(c) => Some(mask(*c, w)),
        ConstVal::Zero => Some(0),
        _ => None,
    }
}

fn eval_icmp_u128(p: &P, x: u128, y: u128, w: u32) -> bool {
    let (x, y) = (mask(x, w), mask(y, w));
    let (sx, sy) = (sext(x, w), sext(y, w));
    match p {
        P::EQ => x == y,
        P::NE => x != y,
        P::ULT => x < y,
        P::ULE => x <= y,
        P::UGT => x > y,
        P::UGE => x >= y,
        P::SLT => sx < sy,
        P::SLE => sx <= sy,
        P::SGT => sx > sy,
        P::SGE => sx >= sy,
    }
}

fn inv_pred(p: &P) -> P {
    match p {
        P::EQ => P::NE,
        P::NE => P::EQ,
        P::ULT => P::UGE,
        P::UGE => P::ULT,
        P::ULE => P::UGT,
        P::UGT => P::ULE,
        P::SLT => P::SGE,
        P::SGE => P::SLT,
        P::SLE => P::SGT,
        P::SGT => P::SLE,
    }
}

fn swap_pred(p: &P) -> P {
    match p {
        P::EQ => P::EQ,
        P::NE => P::NE,
        P::ULT => P::UGT,
        P::UGT => P::ULT,
        P::ULE => P::UGE,
        P::UGE => P::ULE,
        P::SLT => P::SGT,
        P::SGT => P::SLT,
        P::SLE => P::SGE,
        P::SGE => P::SLE,
    }
}

enum NicheSelect {
    /// `select cond, kt, kf` where both arms are integer constants.
    TwoConst {
        cond: Value,
        w_discr: u32,
        kt: u128,
        kf: u128,
    },
    /// `select cond, add(zext?(sub(raw, lo)), off), untagged` (or arms swapped)
    /// where `cond == niche_on_true` iff `(raw - lo) mod 2^w_raw <= r_max`,
    /// `off + r_max <= mask(w_discr)`, and `untagged` is outside `[off, off + r_max]`.
    Range {
        cond: Value,
        niche_on_true: bool,
        raw: Value,
        w_raw: u32,
        w_discr: u32,
        u_lo: u128,
        u_off: u128,
        u_hi: u128,
        u_untagged: u128,
    },
}

fn peel_sub_const(ctx: &Context, st: &State, v: Value, w: u32) -> (Value, u128, Value) {
    if let Some(op) = v.defining_op() {
        if Operation::is_op::<SubOp>(op, ctx) {
            let a = op.deref(ctx).get_operand(ctx, 0);
            let b = op.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_u128(st, b, w) {
                return (a, k, v);
            }
        } else if Operation::is_op::<AddOp>(op, ctx) {
            let a = op.deref(ctx).get_operand(ctx, 0);
            let b = op.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_u128(st, b, w) {
                return (a, mask(0u128.wrapping_sub(k), w), v);
            }
            if let Some(k) = const_u128(st, a, w) {
                return (b, mask(0u128.wrapping_sub(k), w), v);
            }
        }
    }
    (v, 0, v)
}

fn same_sub_const(ctx: &Context, st: &State, v: Value, raw: Value, u_lo: u128, w: u32) -> bool {
    let (r2, lo2, _) = peel_sub_const(ctx, st, v, w);
    r2 == raw && lo2 == u_lo
}

fn parse_niche_select(ctx: &Context, st: &State, sel_v: Value) -> Option<NicheSelect> {
    let w_discr = int_width(ctx, sel_v)?;
    let sop = sel_v.defining_op()?;
    if !Operation::is_op::<SelectOp>(sop, ctx) {
        return None;
    }
    let cond = sop.deref(ctx).get_operand(ctx, 0);
    if int_width(ctx, cond) != Some(1) {
        return None;
    }
    let t = sop.deref(ctx).get_operand(ctx, 1);
    let f = sop.deref(ctx).get_operand(ctx, 2);
    match (const_u128(st, t, w_discr), const_u128(st, f, w_discr)) {
        (Some(kt), Some(kf)) => {
            return Some(NicheSelect::TwoConst {
                cond,
                w_discr,
                kt,
                kf,
            });
        }
        (None, None) => return None,
        _ => {}
    }
    let (niche_on_true, tagged, u_untagged) = if let Some(ku) = const_u128(st, f, w_discr) {
        (true, t, ku)
    } else {
        (false, f, const_u128(st, t, w_discr)?)
    };

    // Peel outer `+ off` / `- (-off)` at `w_discr`.
    let (mid, u_off) = if let Some(mop) = tagged.defining_op() {
        if Operation::is_op::<AddOp>(mop, ctx) {
            let a = mop.deref(ctx).get_operand(ctx, 0);
            let b = mop.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_u128(st, b, w_discr) {
                (a, k)
            } else if let Some(k) = const_u128(st, a, w_discr) {
                (b, k)
            } else {
                (tagged, 0)
            }
        } else if Operation::is_op::<SubOp>(mop, ctx) {
            let a = mop.deref(ctx).get_operand(ctx, 0);
            let b = mop.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_u128(st, b, w_discr) {
                (a, mask(0u128.wrapping_sub(k), w_discr))
            } else {
                (tagged, 0)
            }
        } else {
            (tagged, 0)
        }
    } else {
        (tagged, 0)
    };

    // Peel optional `zext` from narrower `w_raw <= w_discr`.
    let d_val = if let Some(zop) = mid.defining_op()
        && Operation::is_op::<ZExtOp>(zop, ctx)
    {
        zop.deref(ctx).get_operand(ctx, 0)
    } else {
        mid
    };
    let w_raw = int_width(ctx, d_val)?;
    if w_raw > w_discr {
        return None;
    }
    let (raw, u_lo, d_expr) = peel_sub_const(ctx, st, d_val, w_raw);

    // Match `cond` as an `ICmpOp` over `w_raw` establishing `(raw - u_lo) <= u_r`.
    let cop = cond.defining_op()?;
    let ic = Operation::get_op::<ICmpOp>(cop, ctx)?;
    let ca = cop.deref(ctx).get_operand(ctx, 0);
    let cb = cop.deref(ctx).get_operand(ctx, 1);
    if int_width(ctx, ca) != Some(w_raw) {
        return None;
    }
    let mut pred = ic.predicate(ctx);
    if !niche_on_true {
        pred = inv_pred(&pred);
    }
    let (lhs, u_c) = if let Some(k) = const_u128(st, cb, w_raw) {
        (ca, k)
    } else if let Some(k) = const_u128(st, ca, w_raw) {
        pred = swap_pred(&pred);
        (cb, k)
    } else {
        return None;
    };

    let raw_max = mask(!0u128, w_raw);
    let u_r = if lhs == d_expr || same_sub_const(ctx, st, lhs, raw, u_lo, w_raw) {
        match pred {
            P::ULE => u_c,
            P::ULT if u_c > 0 => u_c - 1,
            P::EQ if u_c == 0 => 0,
            _ => return None,
        }
    } else if lhs == raw {
        match pred {
            P::UGE if u_c == u_lo && u_lo > 0 => raw_max - u_lo,
            P::UGT if u_c < raw_max && u_c + 1 == u_lo => raw_max - u_lo,
            P::ULE if u_lo == 0 => u_c,
            P::ULT if u_lo == 0 && u_c > 0 => u_c - 1,
            P::EQ if u_c == u_lo => 0,
            P::SLT if u_c == 0 && u_lo == (1u128 << (w_raw - 1)) => (1u128 << (w_raw - 1)) - 1,
            _ => return None,
        }
    } else {
        return None;
    };

    let discr_max = mask(!0u128, w_discr);
    let u_hi = u_off.checked_add(u_r)?;
    if u_hi > discr_max || (u_untagged >= u_off && u_untagged <= u_hi) {
        return None;
    }
    Some(NicheSelect::Range {
        cond,
        niche_on_true,
        raw,
        w_raw,
        w_discr,
        u_lo,
        u_off,
        u_hi,
        u_untagged,
    })
}

/// Fold comparisons (`icmp`) and switches (`llvm.switch`) on niche-decoded
/// enum discriminants (`select (icmp ...), add(zext?(sub(raw, lo)), off), untagged`
/// and two-constant `select c, K1, K2`) directly to single tests on `raw` or `c`
/// (`PLIRON_NICHE_DISCR=1`).
pub fn fold_niche_discr(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    use core::num::NonZero;
    use pliron::builtin::attributes::IntegerAttr;
    use pliron::builtin::types::IntegerType;
    use pliron::location::Located;
    use pliron::r#type::TypedHandle;
    use pliron::utils::apint::APInt;

    let bname = crate::bisect_name(st, f);
    let bs: Vec<_> = f.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx).collect();
    let mut folds = 0usize;

    for b in bs {
        let bops: Vec<_> = b.deref(ctx).iter(ctx).collect();
        for op in bops {
            if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx) {
                let res = op.deref(ctx).get_result(ctx, 0);
                if !res.is_used(ctx) || int_width(ctx, res) != Some(1) {
                    continue;
                }
                let a0 = op.deref(ctx).get_operand(ctx, 0);
                let a1 = op.deref(ctx).get_operand(ctx, 1);
                let Some(aw) = int_width(ctx, a0) else {
                    continue;
                };
                let mut pred = ic.predicate(ctx);
                let (sv, u_k) = if let Some(k) = const_u128(st, a1, aw) {
                    (a0, k)
                } else if let Some(k) = const_u128(st, a0, aw) {
                    pred = swap_pred(&pred);
                    (a1, k)
                } else {
                    continue;
                };
                let Some(ns) = parse_niche_select(ctx, st, sv) else {
                    continue;
                };
                match ns {
                    NicheSelect::TwoConst {
                        cond,
                        w_discr,
                        kt,
                        kf,
                    } => {
                        if !crate::bisect_in("niche_discr", &bname) {
                            continue;
                        }
                        let bt = eval_icmp_u128(&pred, kt, u_k, w_discr);
                        let bf = eval_icmp_u128(&pred, kf, u_k, w_discr);
                        let i1_ty = res.get_type(ctx);
                        let rep = match (bt, bf) {
                            (true, true) => crate::sroa::mk_const(ctx, st, i1_ty, ConstVal::Bits(1)),
                            (false, false) => crate::sroa::mk_const(ctx, st, i1_ty, ConstVal::Zero),
                            (true, false) => cond,
                            (false, true) => {
                                let one = crate::sroa::mk_const(ctx, st, i1_ty, ConstVal::Bits(1));
                                let xop = XorOp::new(ctx, cond, one).get_operation();
                                xop.insert_before(ctx, op);
                                xop.deref(ctx).get_result(ctx, 0)
                            }
                        };
                        res.replace_all_uses_with(ctx, &rep);
                        Operation::erase(op, ctx);
                        folds += 1;
                    }
                    NicheSelect::Range {
                        cond,
                        niche_on_true,
                        raw,
                        w_raw,
                        w_discr: _,
                        u_lo,
                        u_off,
                        u_hi,
                        u_untagged,
                    } => {
                        if !matches!(pred, P::EQ | P::NE) {
                            continue;
                        }
                        if !crate::bisect_in("niche_discr", &bname) {
                            continue;
                        }
                        let is_eq = matches!(pred, P::EQ);
                        let i1_ty = res.get_type(ctx);
                        let rep = if u_k == u_untagged {
                            let want_cond_true = is_eq != niche_on_true;
                            if want_cond_true {
                                cond
                            } else {
                                let one = crate::sroa::mk_const(ctx, st, i1_ty, ConstVal::Bits(1));
                                let xop = XorOp::new(ctx, cond, one).get_operation();
                                xop.insert_before(ctx, op);
                                xop.deref(ctx).get_result(ctx, 0)
                            }
                        } else if u_k >= u_off && u_k <= u_hi {
                            let target_raw = mask(u_lo.wrapping_add(u_k - u_off), w_raw);
                            let cv = if target_raw == 0 {
                                ConstVal::Zero
                            } else {
                                ConstVal::Bits(target_raw)
                            };
                            let kv = crate::sroa::mk_const(ctx, st, raw.get_type(ctx), cv);
                            let ncmp = ICmpOp::new(
                                ctx,
                                if is_eq { P::EQ } else { P::NE },
                                raw,
                                kv,
                            )
                            .get_operation();
                            ncmp.insert_before(ctx, op);
                            ncmp.deref(ctx).get_result(ctx, 0)
                        } else {
                            let cv = if is_eq { ConstVal::Zero } else { ConstVal::Bits(1) };
                            crate::sroa::mk_const(ctx, st, i1_ty, cv)
                        };
                        res.replace_all_uses_with(ctx, &rep);
                        Operation::erase(op, ctx);
                        folds += 1;
                    }
                }
            } else if let Some(sw) = Operation::get_op::<SwitchOp>(op, ctx) {
                let sv = op.deref(ctx).get_operand(ctx, 0);
                let Some(NicheSelect::Range {
                    raw,
                    w_raw,
                    w_discr,
                    u_lo,
                    u_off,
                    u_hi,
                    u_untagged,
                    ..
                }) = parse_niche_select(ctx, st, sv)
                else {
                    continue;
                };
                if !(1..=128).contains(&w_raw) {
                    continue;
                }
                let cases = sw.cases(ctx);
                if cases.is_empty() {
                    continue;
                }
                // Only rewrite 1-to-1 when `untagged` is not among `cases`
                // and every case lies in `[u_off, u_hi]`, preserving case
                // indices for `pliron_cold_cases` and `st.prof_edges`.
                if !cases.iter().all(|c| {
                    let v = mask(c.value.value().to_u128(), w_discr);
                    v != u_untagged && v >= u_off && v <= u_hi
                }) {
                    continue;
                }
                let Some(raw_ity) = TypedHandle::<IntegerType>::from_handle(raw.get_type(ctx), ctx).ok()
                else {
                    continue;
                };
                if !crate::bisect_in("niche_discr", &bname) {
                    continue;
                }
                let bw = NonZero::new(w_raw as usize).unwrap();
                let new_cases: Vec<SwitchCase> = cases
                    .into_iter()
                    .map(|c| {
                        let v = mask(c.value.value().to_u128(), w_discr);
                        let target_raw = mask(u_lo.wrapping_add(v - u_off), w_raw);
                        SwitchCase {
                            value: IntegerAttr::new(raw_ity, APInt::from_u128(target_raw, bw)),
                            dest: c.dest,
                            dest_opds: c.dest_opds,
                        }
                    })
                    .collect();
                let def_dest = sw.default_dest(ctx);
                let def_opds = sw.default_dest_operands(ctx);
                let loc = op.deref(ctx).loc();
                let cold_attr = op
                    .deref(ctx)
                    .attr_get_id(ctx, &pliron::ident!("pliron_cold_cases"));
                let new_sw = SwitchOp::new(ctx, raw, def_dest, def_opds, new_cases).get_operation();
                {
                    let mut nref = new_sw.deref_mut(ctx);
                    nref.set_loc(loc);
                    if let Some(ca) = cold_attr {
                        nref.attr_set_id(ctx, pliron::ident!("pliron_cold_cases"), ca);
                    }
                }
                if let Some(pe) = st.prof_edges.remove(op) {
                    st.prof_edges.insert(new_sw, pe);
                }
                new_sw.insert_before(ctx, op);
                Operation::erase(op, ctx);
                folds += 1;
            }
        }
    }
    folds
}

/// Value identity modulo the constant table — every use of a literal is a
/// distinct `undef` result sharing a `ConstVal`.
fn canon_eq(st: &State, a: Value, b: Value) -> bool {
    a == b
        || match (st.consts.get(a), st.consts.get(b)) {
            (Some(ConstVal::Zero), Some(ConstVal::Zero)) => true,
            (Some(ConstVal::Bits(x)), Some(ConstVal::Bits(y))) => x == y,
            (Some(ConstVal::Zero), Some(ConstVal::Bits(y)))
            | (Some(ConstVal::Bits(y)), Some(ConstVal::Zero)) => *y == 0,
            _ => false,
        }
}

// ============================ worklist peephole ============================
//
// The default engine. `egg` explored the same identities ~50x slower: it kept
// every variant node so `sub (add x y) y` could match through an `add` still
// resident in the class. A union-find over canonical values reaches the same
// fixpoint: each fold makes the result's canonical its fold target, operands
// are read through `find`, and the only patterns that must look through one
// op — the self-cancelling add/sub and xor chains — consult the defining
// op's node via `defop`.

/// A canonical value: an SSA value or a width-masked constant. The width
/// travels with `C`: `0:i1` and `0:i64` must never share a class — a
/// `K::V` graft (`and` folding to a leaf) on the merged class would let
/// a same-value constant of the wrong width replace a result, and the
/// replacement loop's `replace_all_uses_with` puts it in a wrong-width
/// operand slot (seen live: an i1 `and` operand aliased to `0:i64`,
/// malformed `band.i8 v, iconst.i64` after lowering).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum K {
    V(Value),
    C(u32, u128),
}

/// Union-find over `K` with path compression.
struct Uf {
    parent: FxHashMap<K, K>,
}

impl Uf {
    fn find(&mut self, k: K) -> K {
        let mut root = k;
        while let Some(&p) = self.parent.get(&root) {
            root = p;
        }
        let mut cur = k;
        while let Some(&p) = self.parent.get(&cur) {
            self.parent.insert(cur, root);
            cur = p;
        }
        root
    }
}

/// An op in the covered set, for the worklist.
struct POp {
    result: Value,
    /// Covered op kind; `nargs` of `args` are live.
    ic: Pk,
    args: [Value; 3],
    /// Each operand's integer width — `select` mixes i1 and data widths,
    /// and `icmp` operands are wider than its i1 result.
    aws: [u32; 3],
    /// Result integer width.
    rw: u32,
}

/// Covered op kinds. `Cmp` holds the canonicalized predicate (`pk_of`
/// swaps operand order for `UGT/UGE/SGT/SGE`, so the fold code sees only
/// the </<= forms).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pk {
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Shl,
    LShr,
    AShr,
    Cmp(Ck),
    Select,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ck {
    Eq,
    Ne,
    Ult,
    Ule,
    Slt,
    Sle,
}

impl POp {
    fn nargs(&self) -> usize {
        if self.ic == Pk::Select { 3 } else { 2 }
    }
}

fn run_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> (usize, usize) {
    // Collect the covered ops in layout order.
    let mut ops: Vec<POp> = Vec::new();
    for b in f.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
        for op in b.deref(ctx).iter(ctx) {
            if ops.len() > MAX_OPS || op.deref(ctx).get_num_results() != 1 {
                continue;
            }
            let r = op.deref(ctx).get_result(ctx, 0);
            let Some(rw) = int_width(ctx, r) else {
                continue;
            };
            let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            if !(2..=3).contains(&opnds.len()) {
                continue;
            }
            let mut aws = [rw; 3];
            for (i, &v) in opnds.iter().enumerate() {
                let Some(w) = int_width(ctx, v) else {
                    aws = [0; 3];
                    break;
                };
                aws[i] = w;
            }
            if aws[0] == 0 {
                continue;
            }
            let Some((ic, swap)) = pk_of(ctx, op, opnds.len()) else {
                continue;
            };
            let mut args = [r; 3];
            for (i, &v) in opnds.iter().enumerate() {
                args[i] = v;
            }
            if swap {
                args.swap(0, 1);
                aws.swap(0, 1);
            }
            ops.push(POp {
                result: r,
                ic,
                args,
                aws,
                rw,
            });
        }
    }
    if ops.is_empty() {
        return (0, 0);
    }

    let mut uf = Uf {
        parent: FxHashMap::default(),
    };
    // Result value -> op index, for looking through one still-live op in
    // the self-cancelling chains below.
    let defop: FxHashMap<Value, usize> =
        ops.iter().enumerate().map(|(i, o)| (o.result, i)).collect();

    // Reverse uses: canonical key -> ops reading it. A union moves the
    // list to the new root so those ops re-evaluate.
    let mut uses: FxHashMap<K, Vec<u32>> = FxHashMap::default();
    for (i, o) in ops.iter().enumerate() {
        for (j, &a) in o.args.iter().take(o.nargs()).enumerate() {
            uses.entry(canon(&mut uf, st, a, o.aws[j]))
                .or_default()
                .push(i as u32);
        }
    }

    let mut work: Vec<u32> = (0..ops.len() as u32).rev().collect();
    let mut inw = vec![true; ops.len()];
    while let Some(i) = work.pop() {
        let i = i as usize;
        inw[i] = false;
        let o = &ops[i];
        let mut a = [K::C(0, 0); 3];
        for (j, &v) in o.args.iter().take(o.nargs()).enumerate() {
            a[j] = canon(&mut uf, st, v, o.aws[j]);
        }
        let ft = fold_op(&mut uf, st, &defop, &ops, o.ic, o.aws[0], o.rw, &a);
        if let Some(t) = ft {
            let rk = uf.find(key(st, o.result, o.rw));
            if rk != t {
                // Result canonical joins the fold target's class; ops that
                // read the old canonical re-evaluate.
                uf.parent.insert(rk, t);
                if let Some(us) = uses.remove(&rk) {
                    let l = uses.entry(t).or_default();
                    l.extend_from_slice(&us);
                    for &u in &us {
                        if !inw[u as usize] {
                            inw[u as usize] = true;
                            work.push(u);
                        }
                    }
                }
            }
        }
    }

    // Replace uses: result -> canonical constant or the class's leaf value.
    let (mut nc, mut nv) = (0, 0);
    for (i, o) in ops.iter().enumerate() {
        let r = o.result;
        if !r.is_used(ctx) {
            continue;
        }
        let k = uf.find(key(st, r, o.rw));
        let new = match k {
            K::C(_, c) => {
                nc += 1;
                let ty = r.get_type(ctx);
                let kv = UndefOp::new(ctx, ty).get_operation();
                let kv = kv.deref(ctx).get_result(ctx, 0);
                st.consts.insert(
                    kv,
                    if c == 0 {
                        ConstVal::Zero
                    } else {
                        ConstVal::Bits(c)
                    },
                );
                kv
            }
            // A `K::V` canonical may only replace results it dominates —
            // i.e. values transitively operand to this op through covered
            // defs (operand defs dominate their uses). Class unions can
            // join results whose canonicals share no dominance domain, so
            // membership in the class alone isn't proof.
            K::V(v) if v != r && safe_leaf(&ops, &defop, i, v) => {
                nv += 1;
                v
            }
            _ => continue,
        };
        r.replace_all_uses_with(ctx, &new);
    }
    (nc, nv)
}

/// Is `v` among the values that transitively fed `ops[i]`'s operands
/// through covered defs? Every such value dominates the op's def — and
/// therefore all uses of its result — so it's always a sound replacement
/// target. Bounded DFS: give up (conservatively) past a depth of operand
/// chains no real fold needs.
fn safe_leaf(ops: &[POp], defop: &FxHashMap<Value, usize>, i: usize, v: Value) -> bool {
    let mut seen = FxHashSet::default();
    let mut stack: Vec<Value> = ops[i].args[..ops[i].nargs()].to_vec();
    while let Some(a) = stack.pop() {
        if a == v {
            return true;
        }
        if !seen.insert(a) {
            continue;
        }
        if seen.len() > 256 {
            return false;
        }
        if let Some(&d) = defop.get(&a) {
            stack.extend(ops[d].args[..ops[d].nargs()].iter().copied());
        }
    }
    false
}

/// Canonical key for a value: `st.consts` constants key by masked value,
/// everything else by SSA name.
fn key(st: &State, v: Value, w: u32) -> K {
    match st.consts.get(v) {
        Some(ConstVal::Bits(c)) => K::C(w, mask(*c, w)),
        Some(ConstVal::Zero) => K::C(w, 0),
        _ => K::V(v),
    }
}

fn canon(uf: &mut Uf, st: &State, v: Value, w: u32) -> K {
    uf.find(key(st, v, w))
}

/// The fold rules on canonical operands — the same set the egg `rules()`
/// covered, except `sel-not` (the e-graph's node-shuffling made it cheap;
/// here it would need a `seen` table for a rare rewrite). Returns the
/// canonical the result should join. `aw` is the shared operand width
/// (icmp compares at operand width but folds to i1).
fn fold_op(
    uf: &mut Uf,
    st: &State,
    defop: &FxHashMap<Value, usize>,
    ops: &[POp],
    ic: Pk,
    aw: u32,
    rw: u32,
    a: &[K; 3],
) -> Option<K> {
    let c = |v: u128| Some(K::C(rw, mask(v, rw)));
    let (x, y) = (a[0], a[1]);
    // Look through a still-live defining op for the self-cancelling
    // chains: if `k`'s producer is itself a covered op, yield its kind
    // and canonical operands.
    let mut inner = |k: K| -> Option<(Pk, [K; 2])> {
        let K::V(v) = k else { return None };
        let d = &ops[*defop.get(&v)?];
        Some((
            d.ic,
            [
                canon(uf, st, d.args[0], d.aws[0]),
                canon(uf, st, d.args[1], d.aws[1]),
            ],
        ))
    };
    match ic {
        Pk::Add => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v.wrapping_add(w)),
            (K::C(_, 0), o) | (o, K::C(_, 0)) => Some(o),
            _ => {
                // (add (sub p q) q) -> p, on either operand position.
                for (i, o) in [(x, y), (y, x)] {
                    if let Some((Pk::Sub, [p, q])) = inner(i) {
                        if q == o {
                            return Some(p);
                        }
                    }
                }
                None
            }
        },
        Pk::Sub => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v.wrapping_sub(w)),
            (o, K::C(_, 0)) => Some(o),
            _ if x == y => c(0),
            _ => {
                // (sub (add p q) q) -> p and (sub (add p q) p) -> q.
                if let Some((Pk::Add, [p, q])) = inner(x) {
                    if q == y {
                        return Some(p);
                    }
                    if p == y {
                        return Some(q);
                    }
                }
                None
            }
        },
        Pk::Mul => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v.wrapping_mul(w)),
            (K::C(_, 1), o) | (o, K::C(_, 1)) => Some(o),
            _ => None,
        },
        Pk::And => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v & w),
            _ if x == y => Some(x),
            (K::C(_, v), o) | (o, K::C(_, v)) if v == mask(!0, aw) => Some(o),
            _ => None,
        },
        Pk::Or => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v | w),
            _ if x == y => Some(x),
            (K::C(_, 0), o) | (o, K::C(_, 0)) => Some(o),
            _ => None,
        },
        Pk::Xor => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v ^ w),
            (K::C(_, 0), o) | (o, K::C(_, 0)) => Some(o),
            _ if x == y => c(0),
            _ => {
                // (xor (xor p q) q) -> p, on either operand position and
                // either inner operand (`xor` is commutative).
                for (i, o) in [(x, y), (y, x)] {
                    if let Some((Pk::Xor, [p, q])) = inner(i) {
                        if q == o {
                            return Some(p);
                        }
                        if p == o {
                            return Some(q);
                        }
                    }
                }
                None
            }
        },
        // Out-of-range shift amounts are poison in LLVM; the Cranelift
        // lowering wraps them, so the folds do too.
        Pk::Shl => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v << (w % aw as u128)),
            (o, K::C(_, 0)) => Some(o),
            _ => None,
        },
        Pk::LShr => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c(v >> (w % aw as u128)),
            (o, K::C(_, 0)) => Some(o),
            _ => None,
        },
        Pk::AShr => match (x, y) {
            (K::C(_, v), K::C(_, w)) => c((sext(v, aw) >> (w % aw as u128)) as u128),
            (o, K::C(_, 0)) => Some(o),
            _ => None,
        },
        Pk::Cmp(p) => {
            let (tr, fl) = (c(1), c(0));
            match p {
                Ck::Eq => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((v == w) as u128),
                    _ if x == y => tr,
                    _ => None,
                },
                Ck::Ne => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((v != w) as u128),
                    _ if x == y => fl,
                    (K::C(_, 0), o) | (o, K::C(_, 0)) if aw == 1 => Some(o),
                    _ => None,
                },
                Ck::Ult => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((v < w) as u128),
                    _ if x == y => fl,
                    (_, K::C(_, 0)) => fl,
                    _ => None,
                },
                Ck::Ule => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((v <= w) as u128),
                    _ if x == y => tr,
                    _ => None,
                },
                Ck::Slt => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((sext(v, aw) < sext(w, aw)) as u128),
                    _ if x == y => fl,
                    _ => None,
                },
                Ck::Sle => match (x, y) {
                    (K::C(_, v), K::C(_, w)) => c((sext(v, aw) <= sext(w, aw)) as u128),
                    _ if x == y => tr,
                    _ => None,
                },
            }
        }
        Pk::Select => match a[0] {
            K::C(_, 0) => Some(a[2]),
            K::C(..) => Some(a[1]),
            _ if a[1] == a[2] => Some(a[1]),
            _ => None,
        },
    }
}

/// Covered-op kind plus whether operands were reordered to canonicalize a
/// `>/>=` predicate into its `</<=` form.
fn pk_of(ctx: &Context, op: Ptr<Operation>, nargs: usize) -> Option<(Pk, bool)> {
    let (pk, swap) = if Operation::is_op::<AddOp>(op, ctx) {
        (Pk::Add, false)
    } else if Operation::is_op::<SubOp>(op, ctx) {
        (Pk::Sub, false)
    } else if Operation::is_op::<MulOp>(op, ctx) {
        (Pk::Mul, false)
    } else if Operation::is_op::<AndOp>(op, ctx) {
        (Pk::And, false)
    } else if Operation::is_op::<OrOp>(op, ctx) {
        (Pk::Or, false)
    } else if Operation::is_op::<XorOp>(op, ctx) {
        (Pk::Xor, false)
    } else if Operation::is_op::<ShlOp>(op, ctx) {
        (Pk::Shl, false)
    } else if Operation::is_op::<LShrOp>(op, ctx) {
        (Pk::LShr, false)
    } else if Operation::is_op::<AShrOp>(op, ctx) {
        (Pk::AShr, false)
    } else if Operation::is_op::<SelectOp>(op, ctx) {
        (Pk::Select, false)
    } else if let Some(c) = Operation::get_op::<ICmpOp>(op, ctx) {
        match c.predicate(ctx) {
            P::EQ => (Pk::Cmp(Ck::Eq), false),
            P::NE => (Pk::Cmp(Ck::Ne), false),
            P::ULT => (Pk::Cmp(Ck::Ult), false),
            P::UGT => (Pk::Cmp(Ck::Ult), true),
            P::ULE => (Pk::Cmp(Ck::Ule), false),
            P::UGE => (Pk::Cmp(Ck::Ule), true),
            P::SLT => (Pk::Cmp(Ck::Slt), false),
            P::SGT => (Pk::Cmp(Ck::Slt), true),
            P::SLE => (Pk::Cmp(Ck::Sle), false),
            P::SGE => (Pk::Cmp(Ck::Sle), true),
        }
    } else {
        return None;
    };
    let want = if pk == Pk::Select { 3 } else { 2 };
    (nargs == want).then_some((pk, swap))
}

// r[verify iropt.instcombine]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::domcheck::Dom;
    use pliron::basic_block::BasicBlock;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::parsable::parse_from_str;
    use pliron::value::DefiningEntity;

    /// Two `(x/d)*d` muls in sibling blocks share the same (x, d) pair.
    /// The rewrite mints `x - x%d`; sharing a single `rem` placed before
    /// the first mul leaves the second block's `sub` reading a value
    /// that does not dominate it.
    #[test]
    fn divmul_rem_dominates_each_use() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <builtin.integer i64(builtin.integer i64, builtin.integer i64, builtin.integer i1) variadic = false> [] {
          ^entry(x: builtin.integer i64, d: builtin.integer i64, c: builtin.integer i1):
            llvm.cond_br if c ^a() else ^b()
          ^a():
            q1 = llvm.udiv x, d : builtin.integer i64;
            m1 = llvm.mul q1, d <{nsw=false,nuw=false}> : builtin.integer i64;
            llvm.return m1
          ^b():
            q2 = llvm.udiv x, d : builtin.integer i64;
            m2 = llvm.mul q2, d <{nsw=false,nuw=false}> : builtin.integer i64;
            llvm.return m2
          }
        }
        "#;
        let ctx = &mut Context::new();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let st = &mut State::default();
        let f = crate::inline::blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| crate::inline::ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        assert_eq!(fold_divmul(ctx, st, f), 2);
        // Every op operand defined by an op must dominate its use:
        // same-block defs must precede, other-block defs must dominate.
        let dom = Dom::new(ctx, st, f).unwrap();
        let mut positions: FxHashMap<Ptr<Operation>, usize> = FxHashMap::default();
        for &b in &dom.order {
            for (i, o) in crate::inline::ops(ctx, b).iter().enumerate() {
                positions.insert(*o, i);
            }
        }
        let at = |b: Ptr<BasicBlock>| dom.rpo_idx(b).unwrap();
        for &b in &dom.order {
            for (i, o) in crate::inline::ops(ctx, b).iter().enumerate() {
                for v in o.deref(ctx).operands(ctx) {
                    if let DefiningEntity::Op(d) = v.defining_entity() {
                        let db = d.deref(ctx).get_parent_block().unwrap();
                        let ok = if db == b {
                            positions[&d] < i
                        } else {
                            dom.dom_idx(at(db), at(b))
                        };
                        assert!(ok, "operand of op in {b:?} defined in {db:?} without dominance");
                    }
                }
            }
        }
    }

    /// `st.consts` maps values of *different* widths to the same bit
    /// pattern (inline clones and spec's arg marking can put a covered
    /// op's own result in the table). A covered `and x, -1:i64` whose
    /// result is registered `Zero` folds to `K::V(x)` and grafts its
    /// constant class under `x`; a widthless `K::C` key makes every
    /// `0`-valued fold — at any width — join that class, so a `0:i8`
    /// fold resolves to the i64 leaf `x` instead of materializing an
    /// `i8` constant (seen live as `band.i8 v, iconst.i64` after
    /// lowering). Constants must key by (width, bits).
    #[test]
    fn const_classes_keep_width() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <builtin.integer i8(builtin.integer i64) variadic = false> [] {
          ^entry(x: builtin.integer i64):
            m1 = llvm.constant <builtin.integer <-1: i64>> : builtin.integer i64;
            o = llvm.and x, m1 : builtin.integer i64;
            s = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            n = llvm.constant <builtin.integer <-1: i64>> : builtin.integer i64;
            bm = llvm.icmp s <EQ> n : builtin.integer i8;
            llvm.return bm
          }
        }
        "#;
        let ctx = &mut Context::new();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let st = &mut State::default();
        let f = crate::inline::blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| crate::inline::ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let es: Vec<_> = crate::inline::ops(ctx, crate::inline::blocks(ctx, f)[0])
            .into_iter()
            .collect();
        let res = |i: usize| es[i].deref(ctx).get_result(ctx, 0);
        // Constants as `st.consts` entries, and the poison: `o`'s own
        // result registered `Zero` (the inline-clone marking that put a
        // covered op's result into the class).
        st.consts.insert(res(0), ConstVal::Bits(u64::MAX as u128));
        st.consts.insert(res(2), ConstVal::Bits(7));
        st.consts.insert(res(3), ConstVal::Bits(u64::MAX as u128));
        st.consts.insert(res(1), ConstVal::Zero);
        let (nc, _nv) = run_fn(ctx, st, f);
        // `o` folds `x & -1` to `x` and grafts the zero class under
        // `K::V(x)`; `bm` then folds `7 == -1` to `0:i8`. Width-keyed
        // constants keep `bm` in the `0:i8` class, so it materializes a
        // properly-typed constant; a shared `0` class would hand it the
        // i64 leaf `x` and `safe_leaf` would leave `bm` unfolded.
        assert!(nc >= 1, "bm must resolve to a same-width constant");
    }

    /// `add(sub(x, c), c)` where both ops share the same constant `Value` `c`
    /// (as `PLIRON_CONSTINTER=1` produces by interning identical constant
    /// shells, or any DAG fold sharing `y` in `sub(add(x, y), y)` /
    /// `xor(xor(x, y), y)`). `safe_leaf` must `continue` on an already-visited
    /// operand instead of returning `false`, or the second pop of `c` aborts
    /// the DFS before reaching `x` — the exact bug that left 3 `(v - 1) + 1`
    /// ops unfolded in `miniz_oxide::deflate::core::compress_inner` and caused
    /// a +14.4% `flate2_deflate` regression on x86-64.
    #[test]
    fn safe_leaf_handles_shared_operand() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {
          ^entry(x: builtin.integer i64):
            c = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
            s = llvm.sub x, c <{nsw=false,nuw=false}> : builtin.integer i64;
            a = llvm.add s, c <{nsw=false,nuw=false}> : builtin.integer i64;
            llvm.return a
          }
        }
        "#;
        let ctx = &mut Context::new();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let st = &mut State::default();
        let f = crate::inline::blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| crate::inline::ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let es: Vec<_> = crate::inline::ops(ctx, crate::inline::blocks(ctx, f)[0])
            .into_iter()
            .collect();
        let c_val = es[0].deref(ctx).get_result(ctx, 0);
        st.consts.insert(c_val, ConstVal::Bits(1));
        let (_nc, nv) = run_fn(ctx, st, f);
        assert_eq!(nv, 1, "add(sub(x, c), c) with shared c must fold to x");
    }
}
