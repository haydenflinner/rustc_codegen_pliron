//! `PLIRON_MEMFAST_LEAF` (opt-in): after the pipeline, a runtime-size copy
//! whose inline size tiers survived it becomes a call to the CGU's leaf
//! copy helper (`n <= 2k`), with the libc call kept for larger sizes.
//!
//! The lowering expands a runtime-size `memcpy`/`memmove` at a `small` site
//! into size tiers (`[1,3]`, `[4,7]`, `[8,15]`, `[k,2k]`) in front of the
//! libc call. Most of those sites get a constant or bounded size from the
//! CLIF passes (a length forwarded out of a slot) and fold to a few
//! instructions, so the decision whether a site is worth a call can only be
//! made here: the tiers still standing are a site whose size stayed unknown.
//!
//! A site is found from its libc call `S: v = call memcpy(d, s, n); jump X`.
//! The entry `E` is a block up the single-predecessor chain above `S`; the
//! region `R` is every block reached from `E`'s terminator before `X` or
//! `S`. `R` is *checked*, not pattern-matched: it is interpreted for every
//! `n` in `0..=2k` and for `n = 2k + 1` (abstract values: integers, `s`/`d`
//! plus an offset, bytes loaded from `s`), and is accepted only when
//! - each run with `n <= 2k` ends at `X` having written exactly `d[i] =
//!   s[i]` for `i < n` (or at `S`), passing `X` what `S` passes;
//! - the run with `n = 2k + 1` ends at `S` without a store, and every
//!   branch on it that depends on `n` is an unsigned or equality compare of
//!   `n` itself against a constant of at most `2k` (so every larger `n`
//!   takes the same path);
//! - no block of `R` has a predecessor outside `R` and `E`, and no value
//!   defined in `R` is used outside it.
//!
//! `E`'s terminator then becomes `brif n > 2k, S, S'` with `S': call
//! helper(d, s, n); jump X(..)`, and `R` is removed. Anything the check
//! cannot follow leaves the site as it is. (The interpreted `n` start at
//! what the tests dominating `E` allow: a zero test folded by an earlier
//! one is read from there.)
//!
//! The backend runs [`count`] when it parks a function between the FASTCC
//! phases, defines the helper in a CGU with at least
//! `PLIRON_MEMFAST_LEAF_MIN` (2) such sites, and runs [`run`] in the
//! second phase: the helper is a leaf, so its callers keep their values in
//! the registers it does not touch. A call costs about three instructions
//! more than the tiers it replaces (`bl`, `ret`, a zero test the site had
//! folded); `docs/history/2026-12-22-memcpy-frontier.md`, "B5".

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    self, condcodes::{CondCode, IntCC}, Block, Function, InstBuilder, InstructionData, Opcode, Type, Value,
};
use rustc_hash::{FxHashMap, FxHashSet};

/// How many single-predecessor steps above the libc call's block an entry
/// is looked for.
const MAX_UP: usize = 4;
/// Effects after the libc call a site's tail may have.
const MAX_TAIL: usize = 8;
/// Dominator steps above an entry searched for tests of `n`.
const MAX_DOM: usize = 16;
/// Instructions one interpreted run may execute.
const MAX_STEPS: usize = 256;
/// Depth of the expression walk for values defined outside the region.
const MAX_DEPTH: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Base {
    Src,
    Dst,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AV {
    /// An integer of `bits` bits.
    Int(u64, u32),
    /// `s + off` or `d + off`.
    Ptr(Base, i64),
    /// The low `w` bytes are `s[off..off + w]` (little-endian).
    Data(i64, u32),
}

/// What a site's check needs to know.
struct Site {
    /// Block of the libc call.
    s_blk: Block,
    call: ir::Inst,
    dst: Value,
    src: Value,
    n: Value,
    /// The call's result (`d`), if it has one.
    ret: Option<Value>,
    /// `S`'s effects after the call (stores, calls, the terminator): what
    /// every copy path must end with, up to equivalent operands.
    tail: Vec<ir::Inst>,
}

/// Whether `i` must keep its place (not a pure, non-trapping value).
fn effect(f: &Function, i: ir::Inst) -> bool {
    let op = f.dfg.insts[i].opcode();
    op.is_terminator()
        || op.is_call()
        || op.can_store()
        || op.can_load()
        || op.can_trap()
        || op.other_side_effects()
        || f.dfg.inst_results(i).len() != 1
}

/// `a` (on a copy path) computes what `b` (in `S`) computes: the same value,
/// the same constant, or the same pure operation of equivalent operands.
/// `S`'s use of the call's result stands for `d`.
fn equiv(f: &Function, site: &Site, a: Value, b: Value, depth: u32) -> bool {
    let (a, b) = (f.dfg.resolve_aliases(a), f.dfg.resolve_aliases(b));
    if a == b && Some(a) != site.ret {
        return true;
    }
    if Some(b) == site.ret {
        return a == site.dst;
    }
    if depth == 0 {
        return false;
    }
    let (ir::ValueDef::Result(ia, 0), ir::ValueDef::Result(ib, 0)) = (f.dfg.value_def(a), f.dfg.value_def(b)) else {
        return false;
    };
    if effect(f, ia) || effect(f, ib) || f.dfg.value_type(a) != f.dfg.value_type(b) {
        return false;
    }
    same_shape(f, ia, ib)
        && f.dfg
            .inst_args(ia)
            .iter()
            .zip(f.dfg.inst_args(ib))
            .all(|(&x, &y)| equiv(f, site, x, y, depth - 1))
}

/// Same opcode and immediates; operands not compared.
fn same_shape(f: &Function, ia: ir::Inst, ib: ir::Inst) -> bool {
    let (da, db) = (&f.dfg.insts[ia], &f.dfg.insts[ib]);
    if da.opcode() != db.opcode() || f.dfg.inst_args(ia).len() != f.dfg.inst_args(ib).len() {
        return false;
    }
    // Compare everything but the value operands: map both to one value.
    let z = Value::from_u32(0);
    let mut ca = *da;
    let mut cb = *db;
    match (&mut ca, &mut cb) {
        (InstructionData::Jump { .. }, InstructionData::Jump { .. })
        | (InstructionData::Brif { .. }, InstructionData::Brif { .. }) => {
            let (ba, bb) = (
                da.branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables),
                db.branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables),
            );
            return ba.len() == bb.len()
                && ba.iter().zip(bb).all(|(x, y)| {
                    x.block(&f.dfg.value_lists) == y.block(&f.dfg.value_lists)
                        && x.args(&f.dfg.value_lists).count() == y.args(&f.dfg.value_lists).count()
                });
        }
        (InstructionData::Call { func_ref: fa, .. }, InstructionData::Call { func_ref: fb, .. }) => {
            return fa == fb;
        }
        _ => {}
    }
    // Formats whose operands sit inline (no value list).
    let inline = |d: &InstructionData| {
        matches!(
            d,
            InstructionData::Unary { .. }
                | InstructionData::UnaryImm { .. }
                | InstructionData::UnaryIeee32 { .. }
                | InstructionData::UnaryIeee64 { .. }
                | InstructionData::Binary { .. }
                | InstructionData::Ternary { .. }
                | InstructionData::IntCompare { .. }
                | InstructionData::FloatCompare { .. }
                | InstructionData::Load { .. }
                | InstructionData::Store { .. }
        )
    };
    if !inline(da) || !inline(db) {
        return false;
    }
    for a in ca.arguments_mut(&mut ir::ValueListPool::new()) {
        *a = z;
    }
    for b in cb.arguments_mut(&mut ir::ValueListPool::new()) {
        *b = z;
    }
    ca == cb && f.dfg.ctrl_typevar(ia) == f.dfg.ctrl_typevar(ib)
}

/// The value operands of an effect, block arguments included.
fn effect_values(f: &Function, i: ir::Inst) -> Option<Vec<Value>> {
    let mut out: Vec<Value> = f.dfg.inst_args(i).to_vec();
    for dest in f.dfg.insts[i].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables) {
        for a in dest.args(&f.dfg.value_lists) {
            let ir::BlockArg::Value(v) = a else { return None };
            out.push(v);
        }
    }
    Some(out)
}

struct Interp<'a> {
    f: &'a Function,
    site: &'a Site,
    nval: u64,
    /// Values defined in the region on this run.
    env: FxHashMap<Value, AV>,
    /// `d[i]` holds `s[mem[i]]`.
    mem: Vec<Option<i64>>,
    stores: usize,
    /// Blocks this run passed through.
    seen: Vec<Block>,
    /// Run for `n > 2k`: branches that depend on `n` must be simple.
    big: bool,
    kk: u64,
    /// Last instruction the run could not follow (diagnostics).
    why: String,
}

fn mask(v: u64, bits: u32) -> u64 {
    if bits >= 64 { v } else { v & ((1u64 << bits) - 1) }
}

fn type_bits(t: Type) -> Option<u32> {
    if t.is_int() { Some(t.bits()) } else { None }
}

impl<'a> Interp<'a> {
    fn res(&self, v: Value) -> Value {
        self.f.dfg.resolve_aliases(v)
    }

    /// Whether `v` (outside the region) depends on `n`.
    fn dep_n(&self, v: Value, depth: u32) -> bool {
        let v = self.res(v);
        if v == self.site.n {
            return true;
        }
        if depth == 0 {
            return true;
        }
        match self.f.dfg.value_def(v) {
            ir::ValueDef::Result(i, _) => self
                .f
                .dfg
                .inst_args(i)
                .iter()
                .any(|&a| self.dep_n(a, depth - 1)),
            _ => false,
        }
    }

    fn eval(&self, v: Value, depth: u32) -> Option<AV> {
        let v = self.res(v);
        if v == self.site.n {
            return Some(AV::Int(self.nval, 64));
        }
        if v == self.site.src {
            return Some(AV::Ptr(Base::Src, 0));
        }
        if v == self.site.dst {
            return Some(AV::Ptr(Base::Dst, 0));
        }
        if let Some(&a) = self.env.get(&v) {
            return Some(a);
        }
        if depth == 0 {
            return None;
        }
        let ir::ValueDef::Result(i, 0) = self.f.dfg.value_def(v) else {
            return None;
        };
        // The same computation as the call's operand (a pass rebuilt
        // `base + off` in each tier and in `S`).
        if !effect(self.f, i) {
            for (w, av) in [
                (self.site.src, AV::Ptr(Base::Src, 0)),
                (self.site.dst, AV::Ptr(Base::Dst, 0)),
                (self.site.n, AV::Int(self.nval, 64)),
            ] {
                if equiv(self.f, self.site, v, w, 3) {
                    return Some(av);
                }
            }
        }
        // A value defined in the region is only valid through `env` (a
        // block of the region that this run did not pass).
        if self.f.layout.inst_block(i).is_some_and(|b| self.region_member(b)) {
            return None;
        }
        self.pure(i, depth - 1)
    }

    fn region_member(&self, b: Block) -> bool {
        self.seen.contains(&b)
    }

    /// A pure instruction's result, or `None`.
    fn pure(&self, i: ir::Inst, depth: u32) -> Option<AV> {
        let f = self.f;
        let ty = f.dfg.value_type(f.dfg.first_result(i));
        let bits = type_bits(ty)?;
        let data = &f.dfg.insts[i];
        let op = data.opcode();
        let arg = |k: usize| self.eval(f.dfg.inst_args(i)[k], depth);
        match *data {
            InstructionData::UnaryImm { imm, .. } if op == Opcode::Iconst => {
                Some(AV::Int(mask(imm.bits() as u64, bits), bits))
            }
            InstructionData::IntCompare { cond, .. } => {
                let (AV::Int(x, xb), AV::Int(y, _)) = (arg(0)?, arg(1)?) else {
                    return None;
                };
                Some(AV::Int(cmp(cond, x, y, xb)? as u64, bits))
            }
            InstructionData::Binary { .. } => self.bin(op, arg(0)?, arg(1)?, bits),
            InstructionData::Unary { .. } => {
                let a = arg(0)?;
                match (op, a) {
                    (Opcode::Uextend, AV::Int(x, _)) => Some(AV::Int(x, bits)),
                    (Opcode::Ireduce, AV::Int(x, _)) => Some(AV::Int(mask(x, bits), bits)),
                    (Opcode::Uextend, AV::Data(o, w)) => Some(AV::Data(o, w)),
                    (Opcode::Ireduce, AV::Data(o, w)) => Some(AV::Data(o, w.min(bits / 8))),
                    _ => None,
                }
            }
            InstructionData::Ternary { .. } if op == Opcode::Select => {
                let AV::Int(c, _) = arg(0)? else { return None };
                if c != 0 { arg(1) } else { arg(2) }
            }
            _ => None,
        }
    }

    fn bin(&self, op: Opcode, a: AV, b: AV, bits: u32) -> Option<AV> {
        use AV::*;
        Some(match (op, a, b) {
            (Opcode::Iadd, Int(x, _), Int(y, _)) => Int(mask(x.wrapping_add(y), bits), bits),
            (Opcode::Isub, Int(x, _), Int(y, _)) => Int(mask(x.wrapping_sub(y), bits), bits),
            (Opcode::Imul, Int(x, _), Int(y, _)) => Int(mask(x.wrapping_mul(y), bits), bits),
            (Opcode::Band, Int(x, _), Int(y, _)) => Int(x & y, bits),
            (Opcode::Bor, Int(x, _), Int(y, _)) => Int(x | y, bits),
            (Opcode::Bxor, Int(x, _), Int(y, _)) => Int(x ^ y, bits),
            (Opcode::Ishl, Int(x, _), Int(y, _)) => Int(mask(x << (y % bits as u64), bits), bits),
            (Opcode::Ushr, Int(x, _), Int(y, _)) => Int(x >> (y % bits as u64), bits),
            (Opcode::Iadd, Ptr(p, o), Int(y, _)) | (Opcode::Iadd, Int(y, _), Ptr(p, o)) => {
                Ptr(p, o.wrapping_add(sext(y, bits)))
            }
            (Opcode::Isub, Ptr(p, o), Int(y, _)) => Ptr(p, o.wrapping_sub(sext(y, bits))),
            _ => return None,
        })
    }

    /// Bytes `[off, off + w)` of base `p` against the copy's extent.
    fn in_range(&self, off: i64, w: u32) -> bool {
        off >= 0 && (off as u64).saturating_add(w as u64) <= self.nval
    }

    /// Branch rule of the `n > 2k` run.
    fn simple_cond(&self, c: Value) -> bool {
        if !self.big || !self.dep_n(c, MAX_DEPTH) {
            return true;
        }
        let c = self.res(c);
        if c == self.site.n {
            return true;
        }
        let ir::ValueDef::Result(i, _) = self.f.dfg.value_def(c) else {
            return false;
        };
        // `n cond k` takes one value for every `n > 2k`.
        let simple = |cond: IntCC, k: u64| match cond {
            IntCC::UnsignedLessThan | IntCC::UnsignedGreaterThanOrEqual => k <= self.kk + 1,
            IntCC::Equal
            | IntCC::NotEqual
            | IntCC::UnsignedLessThanOrEqual
            | IntCC::UnsignedGreaterThan => k <= self.kk,
            _ => false,
        };
        match self.f.dfg.insts[i] {
            InstructionData::IntCompare { cond, args, .. } => {
                let (a, b) = (self.res(args[0]), self.res(args[1]));
                let konst = |v: Value| match self.f.dfg.value_def(v) {
                    ir::ValueDef::Result(i, _) => match self.f.dfg.insts[i] {
                        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits() as u64),
                        _ => None,
                    },
                    _ => None,
                };
                if a == self.site.n {
                    konst(b).is_some_and(|k| simple(cond, k))
                } else if b == self.site.n {
                    konst(a).is_some_and(|k| simple(cond.swap_args(), k))
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Bind a successor's block parameters.
    fn enter(&mut self, b: Block, args: &[ir::BlockArg]) -> Option<()> {
        let params: Vec<Value> = self.f.dfg.block_params(b).to_vec();
        if params.len() != args.len() {
            return None;
        }
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            let ir::BlockArg::Value(v) = *a else { return None };
            vals.push(self.eval(v, MAX_DEPTH)?);
        }
        for (p, v) in params.into_iter().zip(vals) {
            self.env.insert(p, v);
        }
        Some(())
    }

    /// Follow one edge out of the current block. `Ok(Some(b))`: go on at
    /// `b`; `Ok(None)`: the run ended (at `X` or `S`, recorded in `end`).
    fn edge(&mut self, dest: ir::BlockCall, end: &mut Option<bool>) -> Option<Option<Block>> {
        let b = dest.block(&self.f.dfg.value_lists);
        let args: Vec<ir::BlockArg> = dest.args(&self.f.dfg.value_lists).collect();
        // An edge straight into the block `S`'s tail only jumps to.
        if let [t] = self.site.tail[..]
            && let InstructionData::Jump { destination, .. } = self.f.dfg.insts[t]
            && destination.block(&self.f.dfg.value_lists) == b
        {
            let want: Vec<ir::BlockArg> = destination.args(&self.f.dfg.value_lists).collect();
            let same = want.len() == args.len()
                && args.iter().zip(&want).all(|(x, y)| match (*x, *y) {
                    (ir::BlockArg::Value(x), ir::BlockArg::Value(y)) => {
                        !self.env.contains_key(&self.res(x)) && equiv(self.f, self.site, x, y, MAX_DEPTH)
                    }
                    _ => false,
                });
            if !same {
                return None;
            }
            *end = Some(true);
            return Some(None);
        }
        if b == self.site.s_blk {
            if !args.is_empty() {
                return None;
            }
            *end = Some(false);
            return Some(None);
        }
        if self.seen.contains(&b) {
            return None;
        }
        self.enter(b, &args)?;
        self.seen.push(b);
        Some(Some(b))
    }

    /// Whether the effects of `b` from `insts[from..]` are `S`'s tail.
    fn at_tail(&self, insts: &[ir::Inst], from: usize) -> bool {
        let f = self.f;
        let rest: Vec<ir::Inst> = insts[from..].iter().copied().filter(|&i| effect(f, i)).collect();
        if rest.len() != self.site.tail.len() {
            return false;
        }
        rest.iter().zip(&self.site.tail).all(|(&a, &b)| {
            if !same_shape(f, a, b) {
                return false;
            }
            let (Some(va), Some(vb)) = (effect_values(f, a), effect_values(f, b)) else {
                return false;
            };
            va.len() == vb.len()
                && va.iter().zip(&vb).all(|(&x, &y)| {
                    // A value this run computed (a loaded byte, an address
                    // in the copy) is not what `S` has.
                    !self.env.contains_key(&f.dfg.resolve_aliases(x)) && equiv(f, self.site, x, y, MAX_DEPTH)
                })
        })
    }

    /// Run from the terminator of `e`. `Some(true)`: ended in a block
    /// whose remaining effects are `S`'s tail, `Some(false)`: at `S`.
    fn run(&mut self, e: Block) -> Option<bool> {
        let mut end = None;
        let mut steps = 0usize;
        let t = self.f.layout.last_inst(e)?;
        self.why = self.f.dfg.display_inst(t).to_string();
        let mut cur = self.terminator_edge(t, &mut end)?;
        while let Some(b) = cur {
            cur = None;
            let insts: Vec<ir::Inst> = self.f.layout.block_insts(b).collect();
            for (k, &i) in insts.iter().enumerate() {
                steps += 1;
                if steps > MAX_STEPS {
                    return None;
                }
                if effect(self.f, i) && self.at_tail(&insts, k) {
                    return Some(true);
                }
                let op = self.f.dfg.insts[i].opcode();
                self.why = self.f.dfg.display_inst(i).to_string();
                if op.is_terminator() {
                    cur = self.terminator_edge(i, &mut end)?;
                    break;
                }
                self.exec(i)?;
            }
            if cur.is_none() && end.is_none() {
                return None;
            }
        }
        end
    }

    fn terminator_edge(&mut self, i: ir::Inst, end: &mut Option<bool>) -> Option<Option<Block>> {
        match self.f.dfg.insts[i] {
            InstructionData::Jump { destination, .. } => self.edge(destination, end),
            InstructionData::Brif { arg, blocks, .. } => {
                if !self.simple_cond(arg) {
                    return None;
                }
                let AV::Int(c, _) = self.eval(arg, MAX_DEPTH)? else { return None };
                self.edge(if c != 0 { blocks[0] } else { blocks[1] }, end)
            }
            _ => None,
        }
    }

    fn exec(&mut self, i: ir::Inst) -> Option<()> {
        let f = self.f;
        let data = &f.dfg.insts[i];
        let op = data.opcode();
        match *data {
            InstructionData::Load { flags, arg, offset, .. } => {
                if f.dfg.mem_flags[flags].volatile() {
                    return None;
                }
                let r = f.dfg.first_result(i);
                let w = match op {
                    Opcode::Load => f.dfg.value_type(r).bytes(),
                    Opcode::Uload8 => 1,
                    Opcode::Uload16 => 2,
                    Opcode::Uload32 => 4,
                    _ => return None,
                };
                let AV::Ptr(Base::Src, o) = self.eval(arg, MAX_DEPTH)? else { return None };
                let o = o.checked_add(i64::from(offset))?;
                if !self.in_range(o, w) {
                    return None;
                }
                self.env.insert(r, AV::Data(o, w));
                Some(())
            }
            InstructionData::Store { flags, args, offset, .. } => {
                if f.dfg.mem_flags[flags].volatile() {
                    return None;
                }
                let w = match op {
                    Opcode::Store => f.dfg.value_type(args[0]).bytes(),
                    Opcode::Istore8 => 1,
                    Opcode::Istore16 => 2,
                    Opcode::Istore32 => 4,
                    _ => return None,
                };
                let AV::Data(so, dw) = self.eval(args[0], MAX_DEPTH)? else { return None };
                if w > dw {
                    return None;
                }
                let AV::Ptr(Base::Dst, o) = self.eval(args[1], MAX_DEPTH)? else { return None };
                let o = o.checked_add(i64::from(offset))?;
                if !self.in_range(o, w) {
                    return None;
                }
                for k in 0..w as i64 {
                    self.mem[(o + k) as usize] = Some(so + k);
                }
                self.stores += 1;
                Some(())
            }
            _ => {
                if effect(f, i) {
                    return None;
                }
                // Lazily: a pure value this run cannot evaluate (the tail's
                // test of something outside the copy) is an error only
                // where a load, store or branch of the copy needs it.
                if let Some(v) = self.pure(i, MAX_DEPTH) {
                    self.env.insert(f.dfg.first_result(i), v);
                }
                Some(())
            }
        }
    }
}

fn sext(y: u64, bits: u32) -> i64 {
    if bits >= 64 { y as i64 } else { ((y << (64 - bits)) as i64) >> (64 - bits) }
}

fn cmp(cond: IntCC, x: u64, y: u64, bits: u32) -> Option<bool> {
    let (sx, sy) = (sext(x, bits), sext(y, bits));
    Some(match cond {
        IntCC::Equal => x == y,
        IntCC::NotEqual => x != y,
        IntCC::UnsignedLessThan => x < y,
        IntCC::UnsignedLessThanOrEqual => x <= y,
        IntCC::UnsignedGreaterThan => x > y,
        IntCC::UnsignedGreaterThanOrEqual => x >= y,
        IntCC::SignedLessThan => sx < sy,
        IntCC::SignedLessThanOrEqual => sx <= sy,
        IntCC::SignedGreaterThan => sx > sy,
        IntCC::SignedGreaterThanOrEqual => sx >= sy,
    })
}

/// The libc copy call of `inst`, as a site: the first effect of its block
/// (`S`), which has no parameters; what follows it is the tail.
fn site_of(f: &Function, inst: ir::Inst, ptr: Type) -> Option<Site> {
    let InstructionData::Call { func_ref, .. } = f.dfg.insts[inst] else { return None };
    if !matches!(
        f.dfg.ext_funcs[func_ref].name,
        ir::ExternalName::LibCall(ir::LibCall::Memcpy | ir::LibCall::Memmove)
    ) {
        return None;
    }
    let args = f.dfg.inst_args(inst);
    if args.len() != 3 {
        return None;
    }
    let (dst, src, n) = (
        f.dfg.resolve_aliases(args[0]),
        f.dfg.resolve_aliases(args[1]),
        f.dfg.resolve_aliases(args[2]),
    );
    if f.dfg.value_type(n) != ptr || f.dfg.value_type(dst) != ptr {
        return None;
    }
    let s_blk = f.layout.inst_block(inst)?;
    if !f.dfg.block_params(s_blk).is_empty() {
        return None;
    }
    let mut before = true;
    let mut tail = Vec::new();
    for i in f.layout.block_insts(s_blk) {
        if i == inst {
            before = false;
            continue;
        }
        if effect(f, i) {
            if before {
                return None;
            }
            tail.push(i);
        }
    }
    if tail.is_empty() || tail.len() > MAX_TAIL {
        return None;
    }
    let ret = f.dfg.inst_results(inst).first().copied();
    Some(Site { s_blk, call: inst, dst, src, n, ret, tail })
}

/// The number of sites of `f` that check (what [`run`] would rewrite).
pub fn count(f: &mut Function, ptr: Type, k: i64, loops: bool) -> usize {
    run_impl(f, ptr, k, loops, None)
}

/// Rewrite the checked sites of `f`; `helper` imports the helper's
/// `FuncRef` (called once, at the first accepted site). `k` is the inline
/// copy's chunk (16 or 8); `loops`: take sites inside loops too. Returns
/// the number of sites rewritten. Little-endian targets only.
pub fn run(
    f: &mut Function,
    ptr: Type,
    k: i64,
    loops: bool,
    helper: &mut dyn FnMut(&mut Function) -> ir::FuncRef,
) -> usize {
    run_impl(f, ptr, k, loops, Some(helper))
}

fn run_impl(
    f: &mut Function,
    ptr: Type,
    k: i64,
    loops: bool,
    mut helper: Option<&mut dyn FnMut(&mut Function) -> ir::FuncRef>,
) -> usize {
    let mut calls = Vec::new();
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if let InstructionData::Call { func_ref, .. } = f.dfg.insts[i]
                && matches!(
                    f.dfg.ext_funcs[func_ref].name,
                    ir::ExternalName::LibCall(ir::LibCall::Memcpy | ir::LibCall::Memmove)
                )
            {
                calls.push(i);
            }
        }
    }
    if calls.is_empty() {
        return 0;
    }
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(f, &cfg);
    let lp = (!loops).then(|| {
        let mut la = cranelift_codegen::loop_analysis::LoopAnalysis::new();
        la.compute(f, &cfg, &dt);
        la
    });
    let kk = 2 * k as u64;
    // Accepted: (site, entry, region).
    let mut ok: Vec<(Site, Block, Vec<Block>)> = Vec::new();
    let mut taken: FxHashSet<Block> = FxHashSet::default();
    let dbg = tracing::enabled!(target: "pliron::copyleaf", tracing::Level::DEBUG);
    for c in calls {
        let Some(site) = site_of(f, c, ptr) else {
            if dbg {
                tracing::debug!(target: "pliron::copyleaf", "refuse shape {c}");
            }
            continue;
        };
        if let Some(la) = &lp
            && la.innermost_loop(site.s_blk).is_some()
        {
            continue;
        }
        let mut e = site.s_blk;
        let mut found = None;
        for _ in 0..MAX_UP {
            let mut preds = cfg.pred_iter(e);
            let (Some(p), None) = (preds.next(), preds.next()) else { break };
            e = p.block;
            if e == site.s_blk {
                break;
            }
            let (lo, hi) = n_range(f, &cfg, &dt, site.n, e);
            match check(f, &site, e, kk, lo, hi) {
                // Keep climbing: the highest entry that checks covers the
                // most tiers (the `[k,2k]` block alone checks for `n >= k`).
                Ok(r) => found = Some((e, r)),
                Err(why) => {
                    if dbg {
                        tracing::debug!(target: "pliron::copyleaf", "refuse {c} entry {e}: {why}");
                    }
                }
            }
        }
        let Some((e, region)) = found else { continue };
        // Every block of the region is entered from the region or `e`.
        let members: FxHashSet<Block> = region.iter().copied().collect();
        let closed = region.iter().all(|&b| {
            cfg.pred_iter(b).all(|p| p.block == e || members.contains(&p.block))
        });
        if !closed || taken.contains(&e) || region.iter().any(|b| taken.contains(b)) {
            continue;
        }
        taken.insert(e);
        taken.extend(region.iter().copied());
        ok.push((site, e, region));
    }
    if ok.is_empty() {
        return 0;
    }
    // No value of a region is used outside it (one pass over `f`).
    let mut owner: FxHashMap<Block, usize> = FxHashMap::default();
    for (k, (_, _, r)) in ok.iter().enumerate() {
        for &b in r {
            owner.insert(b, k);
        }
    }
    let entry_term: FxHashSet<ir::Inst> =
        ok.iter().filter_map(|(_, e, _)| f.layout.last_inst(*e)).collect();
    let mut bad = vec![false; ok.len()];
    for b in f.layout.blocks() {
        let here = owner.get(&b).copied();
        for i in f.layout.block_insts(b) {
            if entry_term.contains(&i) {
                continue;
            }
            let mut check_v = |v: Value| {
                let v = f.dfg.resolve_aliases(v);
                let db = match f.dfg.value_def(v) {
                    ir::ValueDef::Result(di, _) => f.layout.inst_block(di),
                    ir::ValueDef::Param(pb, _) => Some(pb),
                    _ => None,
                };
                if let Some(db) = db
                    && let Some(&k) = owner.get(&db)
                    && here != Some(k)
                {
                    bad[k] = true;
                }
            };
            for &v in f.dfg.inst_args(i) {
                check_v(v);
            }
            for dest in f.dfg.insts[i].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables) {
                for a in dest.args(&f.dfg.value_lists) {
                    if let ir::BlockArg::Value(v) = a {
                        check_v(v);
                    }
                }
            }
        }
    }
    let Some(helper) = helper.as_mut() else {
        return bad.iter().filter(|&&b| !b).count();
    };
    let mut fr = None;
    let mut done = 0;
    for ((site, e, region), bad) in ok.into_iter().zip(bad) {
        if bad {
            continue;
        }
        let h = *fr.get_or_insert_with(|| helper(f));
        let term = f.layout.last_inst(e).unwrap();
        // S': the helper call, then a copy of what `S` does after its call
        // (proven the same as every copy path's tail).
        let s2 = f.dfg.make_block();
        f.layout.insert_block(s2, site.s_blk);
        let mut map: FxHashMap<Value, Value> = FxHashMap::default();
        let s_insts: Vec<ir::Inst> = f.layout.block_insts(site.s_blk).collect();
        for i in s_insts {
            if i == site.call {
                let a = [site.dst, site.src, site.n].map(|v| map.get(&v).copied().unwrap_or(v));
                let mut cur = FuncCursor::new(f).at_bottom(s2);
                cur.ins().call(h, &a);
                if let Some(r) = site.ret {
                    map.insert(r, a[0]);
                }
                continue;
            }
            let ni = f.dfg.clone_inst(i);
            f.dfg.map_inst_values(ni, |v| map.get(&v).copied().unwrap_or(v));
            let old: Vec<Value> = f.dfg.inst_results(i).to_vec();
            let new: Vec<Value> = f.dfg.inst_results(ni).to_vec();
            for (o, n) in old.into_iter().zip(new) {
                map.insert(o, n);
            }
            f.layout.append_inst(ni, s2);
        }
        // E: test the size where the old tiers were.
        {
            let mut cur = FuncCursor::new(f).at_inst(term);
            let big = cur.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, site.n, kk as i64);
            cur.ins().brif(big, site.s_blk, &[], s2, &[]);
            cur.remove_inst();
        }
        for b in region {
            while let Some(i) = f.layout.first_inst(b) {
                f.layout.remove_inst(i);
            }
            f.layout.remove_block(b);
        }
        done += 1;
    }
    done
}

/// What the branches on `n` that dominate `e` leave of its range: the
/// conditions `icmp n, K` (and `brif n`) of blocks up `e`'s dominator chain
/// whose one successor dominates `e`. `[lo, hi]`, inclusive.
fn n_range(
    f: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    dt: &cranelift_codegen::dominator_tree::DominatorTree,
    n: Value,
    e: Block,
) -> (u64, u64) {
    let (mut lo, mut hi) = (0u64, u64::MAX);
    let konst = |v: Value| match f.dfg.value_def(f.dfg.resolve_aliases(v)) {
        ir::ValueDef::Result(i, _) => match f.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits() as u64),
            _ => None,
        },
        _ => None,
    };
    // `n == 0` exactly when `x == k0`: `n = k0 - x`, `n = x - k0`,
    // `n = x + (-k0)`.
    let zx: Option<(Value, u64)> = match f.dfg.value_def(n) {
        ir::ValueDef::Result(i, 0) => match f.dfg.insts[i] {
            InstructionData::Binary { opcode: Opcode::Isub, args } => {
                let (a, b) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
                if let Some(k) = konst(a) {
                    Some((b, k))
                } else {
                    konst(b).map(|k| (a, k))
                }
            }
            InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                let (a, b) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
                if let Some(k) = konst(b) {
                    Some((a, k.wrapping_neg()))
                } else {
                    konst(a).map(|k| (b, k.wrapping_neg()))
                }
            }
            _ => None,
        },
        _ => None,
    };
    let mut b = e;
    for _ in 0..MAX_DOM {
        let Some(ub) = dt.idom(b) else { break };
        b = ub;
        let Some(t) = f.layout.last_inst(ub) else { break };
        let InstructionData::Brif { arg, blocks, .. } = f.dfg.insts[t] else { continue };
        let (bt, bf) = (blocks[0].block(&f.dfg.value_lists), blocks[1].block(&f.dfg.value_lists));
        if bt == bf {
            continue;
        }
        // The edge, not just the successor, must dominate `e`: the
        // successor is entered from `ub` alone.
        let only_from = |x: Block| {
            let mut p = cfg.pred_iter(x);
            matches!((p.next(), p.next()), (Some(q), None) if q.block == ub)
        };
        let taken = if dt.block_dominates(bt, e) && only_from(bt) {
            true
        } else if dt.block_dominates(bf, e) && only_from(bf) {
            false
        } else {
            continue;
        };
        let c = f.dfg.resolve_aliases(arg);
        if let Some((x, 0)) = zx
            && c == x
        {
            if taken {
                lo = lo.max(1);
            } else {
                hi = 0;
            }
            continue;
        }
        if c == n {
            if taken {
                lo = lo.max(1);
            } else {
                hi = 0;
            }
            continue;
        }
        let ir::ValueDef::Result(ci, _) = f.dfg.value_def(c) else { continue };
        let InstructionData::IntCompare { cond, args, .. } = f.dfg.insts[ci] else { continue };
        let (a0, a1) = (f.dfg.resolve_aliases(args[0]), f.dfg.resolve_aliases(args[1]));
        // `x == k0` where `n == 0` exactly when `x == k0`.
        if let Some((x, k0)) = zx
            && matches!(cond, IntCC::Equal | IntCC::NotEqual)
            && ((a0 == x && konst(a1) == Some(k0)) || (a1 == x && konst(a0) == Some(k0)))
        {
            let is_zero = (cond == IntCC::Equal) == taken;
            if is_zero {
                hi = 0;
            } else {
                lo = lo.max(1);
            }
            if lo > hi {
                return (1, 0);
            }
            continue;
        }
        let (cond, k) = if a0 == n && let Some(k) = konst(a1) {
            (cond, k)
        } else if a1 == n && let Some(k) = konst(a0) {
            (cond.swap_args(), k)
        } else {
            continue;
        };
        let cond = if taken { cond } else { cond.complement() };
        match cond {
            IntCC::UnsignedLessThan => hi = hi.min(k.saturating_sub(1)),
            IntCC::UnsignedLessThanOrEqual => hi = hi.min(k),
            IntCC::UnsignedGreaterThan => lo = lo.max(k.saturating_add(1)),
            IntCC::UnsignedGreaterThanOrEqual => lo = lo.max(k),
            IntCC::Equal => {
                lo = lo.max(k);
                hi = hi.min(k);
            }
            IntCC::NotEqual if k == 0 => lo = lo.max(1),
            _ => {}
        }
        // `n u< 0` taken, or the like: no `n` reaches `e`.
        if lo > hi {
            return (1, 0);
        }
    }
    (lo, hi)
}

/// Interpret the region below `e`'s terminator for every size; the
/// region's blocks when the check passes.
fn check(f: &Function, site: &Site, e: Block, kk: u64, lo: u64, hi: u64) -> Result<Vec<Block>, String> {
    let mut region: Vec<Block> = Vec::new();
    let mut stored = false;
    // Only an entry above every tier: one where `n` may still be 1. (The
    // `[k, 2k]` block alone checks for `n >= k`; outlining it saves little
    // and leaves the small tiers inline.)
    if lo > 1 {
        return Err(format!("n >= {lo} here"));
    }
    for nval in lo..=kk + 1 {
        if nval > hi {
            break;
        }
        let big = nval > kk;
        let mut it = Interp {
            f,
            site,
            nval,
            env: FxHashMap::default(),
            mem: vec![None; if big { 0 } else { nval as usize }],
            stores: 0,
            seen: Vec::new(),
            big,
            kk,
            why: String::new(),
        };
        let Some(at_x) = it.run(e) else {
            return Err(format!("n={nval}: stuck at {:?} {}", it.seen.last(), it.why));
        };
        if big {
            if at_x || it.stores != 0 {
                return Err("n>2k: not libc".into());
            }
        } else if at_x && it.mem.iter().enumerate().any(|(i, m)| *m != Some(i as i64)) {
            return Err(format!("n={nval}: wrong bytes"));
        }
        stored |= it.stores != 0;
        for b in it.seen {
            if !region.contains(&b) {
                region.push(b);
            }
        }
    }
    // The run for `n = 0` with nothing to copy may jump straight to `X`;
    // a region of no blocks is still a site (the tiers folded away): leave
    // it, it is not the tiers.
    // No size is copied inline: the site has no tiers (a stride site's
    // `n == 0` test in front of libc), nothing to outline.
    if region.is_empty() || !stored {
        return Err("no tiers".into());
    }
    Ok(region)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::{types, AbiParam, ExtFuncData, ExternalName, Signature, UserExternalName};
    use cranelift_codegen::isa::CallConv;

    fn helper_ref(f: &mut Function) -> ir::FuncRef {
        let mut sig = Signature::new(CallConv::SystemV);
        for _ in 0..3 {
            sig.params.push(AbiParam::new(types::I64));
        }
        let sr = f.import_signature(sig);
        let nr = f.declare_imported_user_function(UserExternalName::new(0, 99));
        f.import_function(ExtFuncData {
            name: ExternalName::User(nr),
            signature: sr,
            colocated: true,
            patchable: false,
        })
    }

    /// The lowering's compact tiers (`k = 16`) in front of `memcpy`.
    const COMPACT: &str = r#"
function %f(i64, i64, i64) -> i64 system_v {
    sig0 = (i64, i64, i64) -> i64 system_v
    fn0 = %Memcpy sig0
block0(v0: i64, v1: i64, v2: i64):
    v50 = iconst.i64 16
    v51 = iconst.i64 32
    v52 = iconst.i64 8
    v53 = iconst.i64 4
    v54 = iconst.i64 1
    v3 = icmp ult v2, v50
    brif v3, block1, block2
block2:
    v4 = icmp ugt v2, v51
    brif v4, block9, block3
block3:
    v5 = iadd v1, v2
    v6 = iadd v0, v2
    v7 = load.i8x16 notrap v1
    v8 = load.i8x16 notrap v5-16
    store notrap v7, v0
    store notrap v8, v6-16
    jump block10
block1:
    v10 = iadd v1, v2
    v11 = iadd v0, v2
    v12 = icmp uge v2, v52
    brif v12, block4, block5
block4:
    v13 = load.i64 notrap v1
    v14 = load.i64 notrap v10-8
    store notrap v13, v0
    store notrap v14, v11-8
    jump block10
block5:
    v15 = icmp uge v2, v53
    brif v15, block6, block7
block6:
    v16 = load.i32 notrap v1
    v17 = load.i32 notrap v10-4
    store notrap v16, v0
    store notrap v17, v11-4
    jump block10
block7:
    brif v2, block8, block10
block8:
    v18 = ushr v2, v54
    v19 = iadd v1, v18
    v20 = iadd v0, v18
    v21 = load.i8 notrap v1
    v22 = load.i8 notrap v19
    v23 = load.i8 notrap v10-1
    store notrap v21, v0
    store notrap v22, v20
    store notrap v23, v11-1
    jump block10
block9:
    v30 = call fn0(v0, v1, v2)
    jump block10
block10:
    return v0
}
"#;

    fn parse(s: &str) -> Function {
        cranelift_reader::parse_functions(s).unwrap().remove(0)
    }

    fn calls_helper(f: &Function) -> bool {
        f.layout.blocks().any(|b| {
            f.layout.block_insts(b).any(|i| match f.dfg.insts[i] {
                InstructionData::Call { func_ref, .. } => {
                    matches!(f.dfg.ext_funcs[func_ref].name, ExternalName::User(_))
                }
                _ => false,
            })
        })
    }

    #[test]
    fn compact_tiers_become_a_helper_call() {
        let mut f = parse(COMPACT);
        // `count` sees the same site and leaves the function alone.
        assert_eq!(count(&mut f, types::I64, 16, true), 1);
        assert!(!calls_helper(&f));
        let n = run(&mut f, types::I64, 16, true, &mut helper_ref);
        assert_eq!(n, 1, "{}", f.display());
        assert!(calls_helper(&f));
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&f, &flags).unwrap();
        // E, S, S' and the join are left.
        assert_eq!(f.layout.blocks().count(), 4, "{}", f.display());
    }

    #[test]
    fn a_wrong_tier_is_left_alone() {
        // The [4,7] tier's second store lands one byte early.
        let bad = COMPACT.replace("store notrap v17, v11-4", "store notrap v17, v11-5");
        let mut f = parse(&bad);
        assert_eq!(run(&mut f, types::I64, 16, true, &mut helper_ref), 0);
        assert!(!calls_helper(&f));
    }

    #[test]
    fn a_tier_that_reads_past_the_source_is_left_alone() {
        let bad = COMPACT.replace("v8 = load.i8x16 notrap v5-16", "v8 = load.i8x16 notrap v5-15");
        let mut f = parse(&bad);
        assert_eq!(run(&mut f, types::I64, 16, true, &mut helper_ref), 0);
    }

    /// The join after the copy (a bounds test of `d[0]`) duplicated into
    /// every tier and into `S`, with `n != 0` known from a dominating test
    /// (the zero test of the tiers folded away), as `str` slice copies come
    /// out of the pipeline.
    const TAILDUP: &str = r#"
function %g(i64, i64, i64, i64) -> i64 system_v {
    sig0 = (i64, i64, i64) -> i64 system_v
    fn0 = %Memcpy sig0
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v60 = iconst.i64 0
    v61 = icmp ne v2, v60
    brif v61, block5, block2
block5:
    v50 = iconst.i64 16
    v3x = icmp ult v2, v50
    brif v3x, block1, block12
block12:
    v51 = iconst.i64 33
    v4 = icmp uge v2, v51
    brif v4, block9, block3
block3:
    v5 = iadd v1, v2
    v6 = iadd v0, v2
    v7 = load.i8x16 notrap v1
    v8 = load.i8x16 notrap v5-16
    store notrap v7, v0
    store notrap v8, v6-16
    v70 = iconst.i64 0
    v71 = icmp ne v3, v70
    brif v71, block7, block8
block1:
    v10 = iadd v1, v2
    v11 = iadd v0, v2
    v52 = iconst.i64 8
    v12 = icmp uge v2, v52
    brif v12, block4, block10
block4:
    v13 = load.i64 notrap v1
    v14 = load.i64 notrap v10-8
    store notrap v13, v0
    store notrap v14, v11-8
    v72 = iconst.i64 0
    v73 = icmp ne v3, v72
    brif v73, block7, block8
block10:
    v53 = iconst.i64 4
    v15 = icmp uge v2, v53
    brif v15, block6, block11
block6:
    v16 = load.i32 notrap v1
    v17 = load.i32 notrap v10-4
    store notrap v16, v0
    store notrap v17, v11-4
    v74 = iconst.i64 0
    v75 = icmp ne v3, v74
    brif v75, block7, block8
block11:
    v54 = iconst.i64 1
    v18 = ushr v2, v54
    v19 = iadd v18, v1
    v20 = iadd v18, v0
    v21 = load.i8 notrap v1
    v22 = load.i8 notrap v19
    v23 = load.i8 notrap v10-1
    store notrap v21, v0
    store notrap v22, v20
    store notrap v23, v11-1
    v76 = iconst.i64 0
    v77 = icmp ne v3, v76
    brif v77, block7, block8
block9:
    v30 = call fn0(v0, v1, v2)
    v78 = iconst.i64 0
    v79 = icmp ne v3, v78
    brif v79, block7, block8
block7:
    return v0
block8:
    return v1
block2:
    return v2
}
"#;

    #[test]
    fn tail_duplicated_tiers_become_a_helper_call() {
        let src = TAILDUP.replace("v3x", "v90");
        let mut f = parse(&src);
        assert_eq!(run(&mut f, types::I64, 16, true, &mut helper_ref), 1, "{}", f.display());
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&f, &flags).unwrap();
        // block0, block5 (entry), S, S', the three returns.
        assert_eq!(f.layout.blocks().count(), 7, "{}", f.display());
    }

    #[test]
    fn a_tail_that_differs_from_s_is_left_alone() {
        // The [4,7] tier's tail tests `v2` where `S` tests `v3`.
        let src = TAILDUP.replace("v3x", "v90").replace("v75 = icmp ne v3, v74", "v75 = icmp ne v2, v74");
        let mut f = parse(&src);
        assert_eq!(run(&mut f, types::I64, 16, true, &mut helper_ref), 0);
    }

    #[test]
    fn without_the_dominating_zero_test_the_byte_tier_is_refused() {
        // `n == 0` would reach the byte tier: nothing says it cannot.
        let src = TAILDUP.replace("v3x", "v90").replace("brif v61, block5, block2", "jump block5");
        let mut f = parse(&src);
        assert_eq!(run(&mut f, types::I64, 16, true, &mut helper_ref), 0);
    }
}
