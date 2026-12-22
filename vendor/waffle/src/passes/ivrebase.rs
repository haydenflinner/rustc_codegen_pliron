//! PLIRON: rebase uses of a loop parameter onto its stepped value
//! (`PLIRON_WIVREBASE`, default on since 2026-12-22, `=0` off).
//!
//! A loop parameter `p` whose back edge passes `a = p + K` (`K` a
//! constant) is still read after `a` exists when the loop body uses `p`
//! below the step, typically its end test (`a = p - 1; ...; t = p - 5;
//! br_if (t != end) H(a)`). Then `p` and `a` overlap, the edge copy
//! `p := a` cannot be coalesced, and every trip runs `local.get a;
//! local.set p`. LLVM's loop strength reduction writes such uses in terms
//! of the stepped value.
//!
//! For each such `(p, a)` the uses of `p` that `a`'s definition
//! dominates are rewritten, when every one of them is one of:
//!
//! - `p + C` or `C + p` -> `a + (C - K)`; `p - C` -> `a + (-C - K)`;
//! - `p == C` -> `a == C + K`; `p != C` -> `a != C + K`.
//!
//! All are exact in two's complement (`p + C = (p + K) + (C - K)` mod
//! 2^n, and `x == y` iff `x + K == y + K`). Ordered compares, memory
//! addresses (the offset add does not wrap) and every other use refuse
//! the pair: a partial rewrite would keep `p` alive and only lengthen
//! `a`'s range. The rewrite only changes operands of existing
//! instructions and adds constants in front of them.

use crate::cfg::CFGInfo;
use crate::entity::EntityRef;
use crate::ir::{Block, FunctionBody, Type, Value, ValueDef};
use crate::Operator;
use std::borrow::Cow;
use std::collections::HashMap;

fn resolve(body: &FunctionBody, mut v: Value) -> Value {
    for _ in 0..1024 {
        match body.values[v] {
            ValueDef::Alias(a) => v = a,
            _ => break,
        }
    }
    v
}

fn konst(body: &FunctionBody, v: Value) -> Option<(Type, u64)> {
    match &body.values[resolve(body, v)] {
        ValueDef::Operator(Operator::I32Const { value }, _, _) => Some((Type::I32, *value as u64)),
        ValueDef::Operator(Operator::I64Const { value }, _, _) => Some((Type::I64, *value)),
        _ => None,
    }
}

fn args(body: &FunctionBody, v: Value) -> &[Value] {
    match &body.values[v] {
        ValueDef::Operator(_, a, _) => &body.arg_pool[*a],
        _ => &[],
    }
}

/// `x` as `p + K` with `p` the given value: `K`.
fn step_of(body: &FunctionBody, x: Value, p: Value) -> Option<u64> {
    let ValueDef::Operator(op, _, _) = &body.values[x] else {
        return None;
    };
    let a = args(body, x);
    if a.len() != 2 {
        return None;
    }
    let (l, r) = (resolve(body, a[0]), resolve(body, a[1]));
    match op {
        Operator::I32Add | Operator::I64Add => {
            if l == p {
                konst(body, r).map(|c| c.1)
            } else if r == p {
                konst(body, l).map(|c| c.1)
            } else {
                None
            }
        }
        Operator::I32Sub | Operator::I64Sub if l == p => konst(body, r).map(|c| c.1.wrapping_neg()),
        _ => None,
    }
}

/// The rewrite of use `u` of `p` given `a = p + k`: the new operator and
/// constant.
fn rebased(body: &FunctionBody, u: Value, p: Value, k: u64) -> Option<(Operator, u64)> {
    let ValueDef::Operator(op, _, _) = &body.values[u] else {
        return None;
    };
    let a = args(body, u);
    if a.len() != 2 {
        return None;
    }
    let (l, r) = (resolve(body, a[0]), resolve(body, a[1]));
    let (c, p_left) = if l == p && r != p {
        (konst(body, r)?.1, true)
    } else if r == p && l != p {
        (konst(body, l)?.1, false)
    } else {
        return None;
    };
    Some(match op {
        Operator::I32Add => (Operator::I32Add, c.wrapping_sub(k)),
        Operator::I64Add => (Operator::I64Add, c.wrapping_sub(k)),
        Operator::I32Sub if p_left => (Operator::I32Add, c.wrapping_neg().wrapping_sub(k)),
        Operator::I64Sub if p_left => (Operator::I64Add, c.wrapping_neg().wrapping_sub(k)),
        Operator::I32Eq | Operator::I32Ne | Operator::I64Eq | Operator::I64Ne => {
            (op.clone(), c.wrapping_add(k))
        }
        _ => return None,
    })
}

/// Returns the number of uses rewritten. Leaves `body` borrowed when
/// there are none.
pub fn run(body: &mut Cow<'_, FunctionBody>) -> usize {
    let b: &FunctionBody = body;
    // Candidate pairs: (header param p, stepped a, K).
    let mut pairs: Vec<(Value, Value, u64)> = Vec::new();
    for blk in b.blocks.iter() {
        b.blocks[blk].terminator.visit_targets(|t| {
            for (i, &arg) in t.args.iter().enumerate() {
                let Some(&(_, p)) = b.blocks[t.block].params.get(i) else {
                    continue;
                };
                let a = resolve(b, arg);
                if let Some(k) = step_of(b, a, p) {
                    if k != 0 && !pairs.iter().any(|&(p2, a2, _)| p2 == p && a2 == a) {
                        pairs.push((p, a, k));
                    }
                }
            }
        });
    }
    if pairs.is_empty() {
        return 0;
    }
    let cfg = CFGInfo::new(b);
    // Users of each candidate `p` (instruction, or a terminator: `None`).
    let want: std::collections::HashSet<Value> = pairs.iter().map(|x| x.0).collect();
    let mut users: HashMap<Value, Vec<(Block, Option<(usize, Value)>)>> = HashMap::new();
    let mut pos: HashMap<Value, (Block, usize)> = HashMap::new();
    for blk in b.blocks.iter() {
        for (i, &iv) in b.blocks[blk].insts.iter().enumerate() {
            pos.insert(iv, (blk, i));
            for &u in args(b, iv) {
                let u = resolve(b, u);
                if want.contains(&u) {
                    users.entry(u).or_default().push((blk, Some((i, iv))));
                }
            }
        }
        b.blocks[blk].terminator.visit_uses(|u| {
            let u = resolve(b, u);
            if want.contains(&u) {
                users.entry(u).or_default().push((blk, None));
            }
        });
    }
    // after(a, blk, i): `a`'s definition dominates position `i` of `blk`
    // (`None`: the terminator).
    let after = |a: Value, blk: Block, i: Option<usize>| -> bool {
        let Some(&(db, di)) = pos.get(&a) else {
            return false;
        };
        if db == blk {
            match i {
                Some(i) => di < i,
                None => true,
            }
        } else {
            cfg.dominates(db, blk)
        }
    };
    let mut plan: Vec<(Value, Value, Operator, u64, Block, usize)> = Vec::new();
    let mut taken: std::collections::HashSet<Value> = std::collections::HashSet::new();
    for &(p, a, k) in &pairs {
        let Some(us) = users.get(&p) else { continue };
        let mut mine = Vec::new();
        let mut ok = true;
        for &(blk, site) in us {
            let i = site.map(|s| s.0);
            if !after(a, blk, i) {
                continue;
            }
            let Some((_, u)) = site else {
                ok = false; // a terminator reads `p` below the step
                break;
            };
            if u == a || taken.contains(&u) {
                ok = false;
                break;
            }
            match rebased(b, u, p, k) {
                Some((op, c)) => mine.push((u, a, op, c, blk, i.unwrap())),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !mine.is_empty() {
            for m in &mine {
                taken.insert(m.0);
            }
            plan.extend(mine);
        }
    }
    if plan.is_empty() {
        return 0;
    }
    let n = plan.len();
    let body = body.to_mut();
    // Insert constants in front of their users, last position first so
    // earlier indices stay valid.
    plan.sort_by(|x, y| (x.4.index(), std::cmp::Reverse(x.5)).cmp(&(y.4.index(), std::cmp::Reverse(y.5))));
    for (u, a, op, c, blk, i) in plan {
        let ty = match op {
            Operator::I64Add | Operator::I64Eq | Operator::I64Ne => Type::I64,
            _ => Type::I32,
        };
        let cop = if ty == Type::I64 {
            Operator::I64Const { value: c }
        } else {
            Operator::I32Const { value: c as u32 }
        };
        let tys = body.single_type_list(ty);
        let noargs = body.arg_pool.from_iter(std::iter::empty());
        let cv = body.add_value(ValueDef::Operator(cop, noargs, tys));
        body.blocks[blk].insts.insert(i, cv);
        body.value_blocks[cv] = blk;
        let list = body.arg_pool.double(a, cv);
        if let ValueDef::Operator(o, args, _) = &mut body.values[u] {
            *o = op;
            *args = list;
        }
    }
    n
}
