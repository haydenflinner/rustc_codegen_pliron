//! PLIRON: dead code elimination of pure instructions
//! (`PLIRON_WDCE`, default on since 2026-12-22, `=0` off).
//!
//! Waffle has no DCE, and the backend gives every instruction in a
//! block a place in the output: an unused pure value is computed and
//! written to a local nobody reads. The pliron emitter leaves such
//! values behind when it folds them away. `waddr` folds `p + k` into a
//! load's offset, and the add stays: `local.get 5; i32.const 40;
//! i32.add; local.set 8; local.get 5; i32.load offset=44; local.set 8`.
//!
//! One worklist pass: use counts over every block's instructions and
//! terminators (aliases and `PickOutput` projections count against the
//! operator they name). A pure operator with no uses is removed, and its
//! operands lose one use each. Only `Operator::is_pure` instructions go
//! (no effects at all: loads, which may trap, and divisions stay).

use crate::entity::EntityRef;
use crate::ir::{FunctionBody, Value, ValueDef};
use std::borrow::Cow;

fn root(body: &FunctionBody, mut v: Value) -> Value {
    // Alias chains end at a definition; a projection names its operator.
    for _ in 0..1024 {
        match body.values[v] {
            ValueDef::Alias(a) => v = a,
            ValueDef::PickOutput(src, _, _) => v = src,
            _ => break,
        }
    }
    v
}

/// An instruction's operands. Instruction lists may hold entries that
/// are not operators (a `None` left by an earlier rewrite, which
/// `ValueDef::visit_uses` panics on): those use nothing.
fn args(body: &FunctionBody, v: Value) -> &[Value] {
    match &body.values[v] {
        ValueDef::Operator(_, a, _) => &body.arg_pool[*a],
        _ => &[],
    }
}

/// Removes unused pure instructions. Leaves `body` borrowed when there
/// are none. Returns the number removed.
pub fn run(body: &mut Cow<'_, FunctionBody>) -> usize {
    let b: &FunctionBody = body;
    let n = b.values.len();
    let mut uses = vec![0u32; n];
    let mut in_block = vec![false; n];
    for blk in b.blocks.iter() {
        for &iv in &b.blocks[blk].insts {
            if let Some(x) = in_block.get_mut(iv.index()) {
                *x = true;
            }
            for &u in args(b, iv) {
                let r = root(b, u);
                if let Some(c) = uses.get_mut(r.index()) {
                    *c = c.saturating_add(1);
                }
            }
        }
        b.blocks[blk].terminator.visit_uses(|u| {
            let r = root(b, u);
            if let Some(c) = uses.get_mut(r.index()) {
                *c = c.saturating_add(1);
            }
        });
    }
    let removable = |v: Value, uses: &[u32], in_block: &[bool]| -> bool {
        in_block[v.index()]
            && uses[v.index()] == 0
            && matches!(&b.values[v], ValueDef::Operator(op, _, _) if op.is_pure())
    };
    let mut work: Vec<Value> = Vec::new();
    for blk in b.blocks.iter() {
        for &iv in &b.blocks[blk].insts {
            if removable(iv, &uses, &in_block) {
                work.push(iv);
            }
        }
    }
    if work.is_empty() {
        return 0;
    }
    let mut dead = vec![false; n];
    while let Some(v) = work.pop() {
        if dead[v.index()] {
            continue;
        }
        dead[v.index()] = true;
        for &u in args(b, v) {
            let r = root(b, u);
            if let Some(c) = uses.get_mut(r.index()) {
                *c -= 1;
                if *c == 0 && !dead[r.index()] && removable(r, &uses, &in_block) {
                    work.push(r);
                }
            }
        }
    }
    let removed = dead.iter().filter(|&&d| d).count();
    let body = body.to_mut();
    for blk in body.blocks.iter().collect::<Vec<_>>() {
        body.blocks[blk].insts.retain(|iv| !dead[iv.index()]);
    }
    removed
}
