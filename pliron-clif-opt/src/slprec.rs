//! `PLIRON_SLP_REC` (opt-in): SLP across the lanes of a loop recurrence.
//!
//! png's Paeth unfilter runs one filter per channel per pixel, and each
//! channel's output feeds the same channel of the next pixel: the chain is
//! serial across pixels, but the channels are independent. LLVM does not
//! break the chain: its SLP vectorizer packs the channel trees into one
//! `i16x4` tree (RGBA) and keeps the loop-carried `a` (left) and `c`
//! (upper-left) channels in vector registers, about 25 instructions a pixel
//! against our ~120 scalar ones. For RGB it packs two channels and leaves
//! the third scalar (about 54 a pixel); this pass packs all three.
//!
//! The shape, in one loop body block `B` whose terminator is the only back
//! edge to header `H`:
//!
//! - `K` (3 to 8) narrow stores `store.i8 v_j, base + off + j`;
//! - the stored values are isomorphic trees over pure integer ops
//!   (`iadd isub imul band bor bxor iabs smin smax umin umax icmp select
//!   uextend sextend ireduce`), byte loads at `ptr + o + j` (possibly
//!   zero-extended: `ireduce.T (uload8.i32 ..)`), constants, and `H`'s
//!   params `p_j`;
//! - every group of lane params is fed on the back edge by the lanes of one
//!   tree node (the stored values, or the loaded bytes);
//! - nothing outside the tree, the stores and those back-edge slots reads a
//!   lane value.
//!
//! Each node of scalar type `T` becomes a 128-bit vector of `T` whose low
//! `K` lanes hold the lanes; the group of params becomes one vector param;
//! the `K` stores become one store per power-of-two chunk of the `K` bytes
//! (`3 = 2 + 1`: `str h` of lane 0, `strb` of byte lane 2), and a `K`-byte
//! row load the same chunks (`ldr h`, then an `insertlane`). Loads
//! move to the emission point (the last member store): every member store
//! that came before a packed load must be disjoint from it (same base and
//! other bytes, or distinct `noalias` roots), and nothing else in between
//! may write memory. The scalar tree, the stores and the old params go.
//!
//! The pass runs after `fuse`, when the body is one block and the rows are
//! still separate induction pointers (later strength reduction rewrites one
//! as the other plus a difference, which hides the roots).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, Block, BlockArg, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode,
    Type, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::loadfwd::{self, Root};
use crate::slp::{acc_loops, base_off, edge_args, set_edge_args, AccLoop};

const MAX_NODES: usize = 256;

#[derive(Clone, Debug)]
enum Kind {
    Op { op: Opcode, cc: Option<IntCC>, args: SmallVec<[usize; 3]> },
    /// Byte lanes at `base + off + j`, zero-extended to the node's type.
    Load { base: Value, off: i64 },
    /// Header param indexes, one per lane; `back` is the node whose lanes
    /// the back edge passes.
    Param { idx: SmallVec<[usize; 8]>, back: Option<usize> },
    Const,
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    ty: Type,
    lanes: SmallVec<[Value; 8]>,
}

struct Tree<'a> {
    func: &'a Function,
    b: Block,
    h: Block,
    k: usize,
    nodes: Vec<Node>,
    memo: FxHashMap<Value, usize>,
    /// Every scalar inst the tree consumes (ops, loads, the reduces of
    /// load leaves).
    insts: FxHashSet<Inst>,
    /// Scalar loads with their (base, byte offset).
    loads: Vec<(Inst, Value, i64)>,
}

fn int_ty(t: Type) -> bool {
    matches!(t, types::I8 | types::I16 | types::I32)
}

fn vec_ty(t: Type) -> Type {
    t.by(128 / t.bits()).expect("128-bit vector of a lane type")
}

fn inst_of(func: &Function, v: Value) -> Option<Inst> {
    match func.dfg.try_resolved_value_def(v)? {
        ValueDef::Result(i, 0) => Some(i),
        _ => None,
    }
}

/// A byte load `load.i8` / `uload8.iN` at `notrap` flags: `(base, off)`.
fn byte_load(func: &Function, i: Inst) -> Option<(Value, i64)> {
    let InstructionData::Load { opcode, arg, flags, offset } = func.dfg.insts[i] else {
        return None;
    };
    let fl = func.dfg.mem_flags[flags];
    if !fl.notrap() || fl.explicit_endianness().is_some_and(|e| e != cranelift_codegen::ir::Endianness::Little) {
        return None;
    }
    let ok = match opcode {
        Opcode::Load => func.dfg.ctrl_typevar(i) == types::I8,
        Opcode::Uload8 => true,
        _ => false,
    };
    if !ok {
        return None;
    }
    let (b, o) = base_off(func, arg);
    Some((b, o + i64::from(i32::from(offset))))
}

impl Tree<'_> {
    fn in_b(&self, i: Inst) -> bool {
        self.func.layout.inst_block(i) == Some(self.b)
    }

    /// A load leaf: lane `j` reads the byte at `base + off + j`, zero-extended
    /// to `ty`. `vals` are `load.i8`, `uload8.ty`, or `ireduce.ty (uload8.iN)`.
    fn load_leaf(&mut self, vals: &[Value], ty: Type) -> Option<(Value, i64, SmallVec<[Inst; 16]>)> {
        let mut used: SmallVec<[Inst; 16]> = SmallVec::new();
        let mut first: Option<(Value, i64)> = None;
        for (j, &v) in vals.iter().enumerate() {
            let i = inst_of(self.func, v)?;
            if !self.in_b(i) {
                return None;
            }
            let (li, extra) = match self.func.dfg.insts[i] {
                InstructionData::Unary { opcode: Opcode::Ireduce, arg } => (inst_of(self.func, arg)?, Some(i)),
                _ => (i, None),
            };
            if !self.in_b(li) {
                return None;
            }
            let (b, o) = byte_load(self.func, li)?;
            // `load.i8` reached through an `ireduce` cannot happen (nothing
            // narrower than i8); `uload8` read at its own type is the leaf.
            if extra.is_none() && self.func.dfg.ctrl_typevar(li) != ty {
                return None;
            }
            match first {
                None => first = Some((b, o)),
                Some((b0, o0)) => {
                    if self.func.dfg.resolve_aliases(b) != self.func.dfg.resolve_aliases(b0) || o != o0 + j as i64 {
                        return None;
                    }
                }
            }
            used.push(li);
            used.extend(extra);
        }
        let (b, o) = first?;
        Some((b, o, used))
    }

    fn node(&mut self, vals: &[Value], depth: usize) -> Option<usize> {
        if depth > 24 || self.nodes.len() >= MAX_NODES {
            return None;
        }
        let func = self.func;
        let vals: SmallVec<[Value; 8]> = vals.iter().map(|&v| func.dfg.resolve_aliases(v)).collect();
        if let Some(&n) = self.memo.get(&vals[0]) {
            return (self.nodes[n].lanes == vals).then_some(n);
        }
        let ty = func.dfg.value_type(vals[0]);
        if !int_ty(ty) || vals.iter().any(|&v| func.dfg.value_type(v) != ty) {
            return None;
        }
        // A value repeated across lanes is a splat; only constants may be.
        let distinct: FxHashSet<Value> = vals.iter().copied().collect();
        let kind = match func.dfg.value_def(vals[0]) {
            ValueDef::Param(pb, _) if pb == self.h => {
                let mut idx = SmallVec::new();
                for &v in &vals {
                    match func.dfg.value_def(v) {
                        ValueDef::Param(b, n) if b == self.h => idx.push(n),
                        _ => return None,
                    }
                }
                if distinct.len() != vals.len() {
                    return None;
                }
                Kind::Param { idx, back: None }
            }
            ValueDef::Result(i, 0) => {
                if vals.iter().all(|&v| {
                    inst_of(func, v).is_some_and(|x| func.dfg.insts[x].opcode() == Opcode::Iconst)
                }) {
                    Kind::Const
                } else {
                    if distinct.len() != vals.len() {
                        return None;
                    }
                    let op = func.dfg.insts[i].opcode();
                    // Load leaves first: the bare load, or a reduce of one.
                    let is_load = matches!(op, Opcode::Load | Opcode::Uload8)
                        || (op == Opcode::Ireduce
                            && inst_of(func, func.dfg.inst_args(i)[0])
                                .is_some_and(|x| matches!(func.dfg.insts[x].opcode(), Opcode::Uload8)));
                    if is_load {
                        let (base, off, used) = self.load_leaf(&vals, ty)?;
                        for &u in &used {
                            if let Some((b, o)) = byte_load(func, u) {
                                self.loads.push((u, b, o));
                            }
                            self.insts.insert(u);
                        }
                        Kind::Load { base, off }
                    } else {
                        if !self.in_b(i) {
                            return None;
                        }
                        let ok = matches!(
                            op,
                            Opcode::Iadd
                                | Opcode::Isub
                                | Opcode::Imul
                                | Opcode::Band
                                | Opcode::Bor
                                | Opcode::Bxor
                                | Opcode::Iabs
                                | Opcode::Smin
                                | Opcode::Smax
                                | Opcode::Umin
                                | Opcode::Umax
                                | Opcode::Icmp
                                | Opcode::Select
                                | Opcode::Uextend
                                | Opcode::Sextend
                                | Opcode::Ireduce
                        );
                        if !ok {
                            return None;
                        }
                        let cc = match func.dfg.insts[i] {
                            InstructionData::IntCompare { cond, .. } => Some(cond),
                            _ => None,
                        };
                        let nargs = func.dfg.inst_args(i).len();
                        let mut insts: SmallVec<[Inst; 8]> = SmallVec::new();
                        for &v in &vals {
                            let x = inst_of(func, v)?;
                            if !self.in_b(x)
                                || func.dfg.insts[x].opcode() != op
                                || func.dfg.inst_args(x).len() != nargs
                            {
                                return None;
                            }
                            if let InstructionData::IntCompare { cond, .. } = func.dfg.insts[x]
                                && Some(cond) != cc
                            {
                                return None;
                            }
                            insts.push(x);
                        }
                        let mut args: SmallVec<[usize; 3]> = SmallVec::new();
                        for q in 0..nargs {
                            let col: SmallVec<[Value; 8]> =
                                insts.iter().map(|&x| func.dfg.inst_args(x)[q]).collect();
                            args.push(self.node(&col, depth + 1)?);
                        }
                        // `select`'s condition must be a compare (a lane mask).
                        if op == Opcode::Select
                            && !matches!(self.nodes[args[0]].kind, Kind::Op { op: Opcode::Icmp, .. })
                        {
                            return None;
                        }
                        // An `icmp` is only read by `select`s (checked at use).
                        for &x in &insts {
                            self.insts.insert(x);
                        }
                        Kind::Op { op, cc, args }
                    }
                }
            }
            _ => return None,
        };
        let n = self.nodes.len();
        self.nodes.push(Node { kind, ty, lanes: vals.clone() });
        self.memo.insert(vals[0], n);
        Some(n)
    }
}

/// The object a pointer `v` in loop `lp` is based on: an induction param of
/// the header (entry value `e`, back edge `v + c`) is based on `e`'s root.
fn ptr_root(
    func: &Function,
    ps: &crate::vmap::VMap<Value>,
    na: &FxHashSet<Value>,
    lp: &AccLoop,
    v: Value,
) -> Option<Root> {
    let v = func.dfg.resolve_aliases(v);
    let mut base = v;
    if let ValueDef::Param(b, n) = func.dfg.value_def(v)
        && b == lp.h
    {
        let back = match edge_args(func, lp.latch, lp.h)?.get(n)? {
            BlockArg::Value(x) => *x,
            _ => return None,
        };
        let (bb, _) = base_off(func, back);
        if bb != v {
            return None;
        }
        let mut e0 = None;
        for &ei in &lp.entries {
            let e = match edge_args(func, ei, lp.h)?.get(n)? {
                BlockArg::Value(x) => func.dfg.resolve_aliases(*x),
                _ => return None,
            };
            if e0.is_some_and(|x| x != e) {
                return None;
            }
            e0 = Some(e);
        }
        base = e0?;
    }
    Some(loadfwd::norm_root(func, ps, na, base).0)
}

struct Plan {
    nodes: Vec<Node>,
    root: usize,
    stores: Vec<Inst>,
    insts: FxHashSet<Inst>,
    base: Value,
    off: i64,
    flags: MemFlagsData,
    emit: Inst,
    body: Option<Block>,
}

fn plan(
    func: &Function,
    us: &crate::uses::Uses,
    na: &FxHashSet<Value>,
    ps: &crate::vmap::VMap<Value>,
    lp: &AccLoop,
    b: Block,
    stores: &[Inst],
) -> Option<Plan> {
    let k = stores.len();
    let vals: SmallVec<[Value; 8]> = stores.iter().map(|&s| func.dfg.inst_args(s)[0]).collect();
    let mut t = Tree {
        func,
        b,
        h: lp.h,
        k,
        nodes: Vec::new(),
        memo: FxHashMap::default(),
        insts: FxHashSet::default(),
        loads: Vec::new(),
    };
    let root = t.node(&vals, 0)?;
    if t.nodes[root].ty != types::I8 {
        return None;
    }
    let nops = t.nodes.iter().filter(|n| matches!(n.kind, Kind::Op { .. })).count();
    if nops < 3 {
        return None;
    }
    // Every node fits a 128-bit vector at `k` lanes.
    if t.nodes.iter().any(|n| n.ty.bits() as usize * t.k > 128) {
        return None;
    }
    // Back-edge slots: lane param groups fed by one node's lanes.
    let bargs = edge_args(func, lp.latch, lp.h)?;
    let bvals: Vec<Option<Value>> = bargs
        .iter()
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(*v)),
            _ => None,
        })
        .collect();
    let mut slot_ok: FxHashSet<usize> = FxHashSet::default();
    let nn = t.nodes.len();
    for n in 0..nn {
        let Kind::Param { idx, .. } = t.nodes[n].kind.clone() else { continue };
        let v0 = bvals.get(idx[0]).copied().flatten()?;
        let &m = t.memo.get(&v0)?;
        if t.nodes[m].ty != t.nodes[n].ty {
            return None;
        }
        for (j, &q) in idx.iter().enumerate() {
            if bvals.get(q).copied().flatten() != Some(t.nodes[m].lanes[j]) {
                return None;
            }
            slot_ok.insert(q);
        }
        if let Kind::Param { back, .. } = &mut t.nodes[n].kind {
            *back = Some(m);
        }
    }
    // Uses: lane values are read only inside the tree, by the member stores,
    // or in the back-edge slots just checked.
    let store_set: FxHashSet<Inst> = stores.iter().copied().collect();
    for n in &t.nodes {
        if matches!(n.kind, Kind::Const) {
            continue;
        }
        for &v in &n.lanes {
            for &(_, u) in us.sites(v) {
                if func.layout.inst_block(u).is_none() {
                    continue;
                }
                if t.insts.contains(&u) || store_set.contains(&u) {
                    continue;
                }
                if u == lp.latch {
                    // Every occurrence must be a checked slot.
                    for (q, a) in bvals.iter().enumerate() {
                        if *a == Some(v) && !slot_ok.contains(&q) {
                            return None;
                        }
                    }
                    if func.dfg.inst_args(u).iter().any(|&a| func.dfg.resolve_aliases(a) == v) {
                        return None; // a condition or a non-edge operand
                    }
                    // Other destinations of the latch (exit args).
                    let mut seen = 0;
                    for bc in func.dfg.insts[u].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                        for a in bc.args(&func.dfg.value_lists) {
                            if let BlockArg::Value(x) = a
                                && func.dfg.resolve_aliases(x) == v
                                && bc.block(&func.dfg.value_lists) != lp.h
                            {
                                seen += 1;
                            }
                        }
                    }
                    if seen > 0 {
                        return None;
                    }
                    continue;
                }
                return None;
            }
        }
        // The raw loads behind reduced load leaves: only the tree reads them.
        if let Kind::Load { .. } = n.kind {
            for &v in &n.lanes {
                let i = inst_of(func, v)?;
                if let InstructionData::Unary { opcode: Opcode::Ireduce, arg } = func.dfg.insts[i] {
                    for &(_, u) in us.sites(func.dfg.resolve_aliases(arg)) {
                        if func.layout.inst_block(u).is_some() && !t.insts.contains(&u) {
                            return None;
                        }
                    }
                }
            }
        }
        if let Kind::Param { back, .. } = n.kind
            && back.is_none()
        {
            return None;
        }
    }
    // An `icmp` node is read only as a `select` condition.
    for n in &t.nodes {
        if let Kind::Op { op, args, .. } = &n.kind {
            for (q, &a) in args.iter().enumerate() {
                let is_cmp = matches!(t.nodes[a].kind, Kind::Op { op: Opcode::Icmp, .. });
                if is_cmp && !(*op == Opcode::Select && q == 0) {
                    return None;
                }
            }
        }
    }
    if matches!(t.nodes[root].kind, Kind::Op { op: Opcode::Icmp, .. }) {
        return None;
    }
    // Member stores: one base, consecutive bytes, plain little-endian flags.
    let (sbase, soff) = {
        let InstructionData::Store { args, offset, .. } = func.dfg.insts[stores[0]] else { return None };
        let (bb, o) = base_off(func, args[1]);
        (bb, o + i64::from(i32::from(offset)))
    };
    let flags = func.dfg.mem_flags[func.dfg.insts[stores[0]].memflags()?];
    // Memory order in `b`.
    let pos: FxHashMap<Inst, usize> = func.layout.block_insts(b).enumerate().map(|(p, i)| (i, p)).collect();
    let emit = *stores.iter().max_by_key(|s| pos[s])?;
    let lo = t
        .loads
        .iter()
        .map(|l| pos[&l.0])
        .chain(stores.iter().map(|s| pos[s]))
        .min()?;
    let hi = pos[&emit];
    let load_set: FxHashSet<Inst> = t.loads.iter().map(|l| l.0).collect();
    for i in func.layout.block_insts(b).skip(lo).take(hi - lo + 1) {
        if store_set.contains(&i) || load_set.contains(&i) {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        if op.can_store() || op.is_call() || op.other_side_effects() || op.can_trap() || op.can_load() {
            return None;
        }
    }
    let sroot = ptr_root(func, ps, na, lp, sbase);
    let na_root = |r: Root| matches!(r, Root::V(v) if na.contains(&v));
    for &(l, lb, lo_) in &t.loads {
        for (j, &s) in stores.iter().enumerate() {
            if pos[&s] > pos[&l] {
                continue;
            }
            let so = soff + j as i64;
            if func.dfg.resolve_aliases(lb) == func.dfg.resolve_aliases(sbase) {
                if lo_ == so {
                    return None;
                }
                continue;
            }
            let lr = ptr_root(func, ps, na, lp, lb)?;
            let sr = sroot?;
            let proven = match (lr, sr) {
                (Root::S(a), Root::S(c)) => a != c,
                _ => lr != sr && ((na_root(lr) && (na_root(sr) || matches!(sr, Root::S(_)))) || (na_root(sr) && matches!(lr, Root::S(_)))),
            };
            if !proven {
                return None;
            }
        }
    }
    // Constants defined in `b` must come before `emit`.
    for nd in &t.nodes {
        if matches!(nd.kind, Kind::Const) {
            for &v in &nd.lanes {
                let i = inst_of(func, v)?;
                if func.layout.inst_block(i) == Some(b) && pos[&i] >= hi {
                    return None;
                }
            }
        }
    }
    let mut insts = t.insts;
    for &s in stores {
        insts.remove(&s);
    }
    Some(Plan { nodes: t.nodes, root, stores: stores.to_vec(), insts, base: sbase, off: soff, flags, emit, body: Some(b) })
}

fn widen(c: &mut FuncCursor, mut v: Value, from: Type, to: Type, signed: bool) -> Value {
    let mut t = from;
    while t.bits() < to.bits() {
        v = if signed { c.ins().swiden_low(v) } else { c.ins().uwiden_low(v) };
        t = t.double_width().unwrap();
    }
    v
}

/// Lanes of `from` truncated to `to`: one even-half `shuffle` per halving
/// (aarch64 `uzp1`). Only the low lanes matter.
fn narrow(c: &mut FuncCursor, mut v: Value, from: Type, to: Type) -> Value {
    let le = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
    let mut t = from;
    while t.bits() > to.bits() {
        let h = t.half_width().unwrap();
        let w = t.bytes() as usize;
        let hw = h.bytes() as usize;
        let mut mask = Vec::with_capacity(16);
        for lane in 0..16 / hw {
            for byte in 0..hw {
                mask.push((lane * w + byte) as u8);
            }
        }
        let imm = c.func.dfg.immediates.push(cranelift_codegen::ir::ConstantData::from(mask.as_slice()));
        let b = c.ins().bitcast(types::I8X16, le, v);
        let s = c.ins().shuffle(b, b, imm);
        v = c.ins().bitcast(vec_ty(h), le, s);
        t = h;
    }
    v
}

/// A mask of `from`-wide lanes as `to`-wide lanes (truncating keeps 0/-1).
fn remask(c: &mut FuncCursor, mut v: Value, from: Type, to: Type) -> Value {
    if from.bits() > to.bits() {
        return narrow(c, v, from, to);
    }
    let mut t = from;
    while t.bits() < to.bits() {
        v = c.ins().swiden_low(v);
        t = t.double_width().unwrap();
    }
    v
}

fn lane_vec(c: &mut FuncCursor, vt: Type, lanes: &[Value]) -> Value {
    let lanes: Vec<Value> = lanes.iter().map(|&v| c.func.dfg.resolve_aliases(v)).collect();
    let mut v = c.ins().splat(vt, lanes[0]);
    if lanes.iter().any(|&x| x != lanes[0]) {
        for (q, &x) in lanes.iter().enumerate().skip(1) {
            v = c.ins().insertlane(v, x, q as u8);
        }
    }
    v
}

/// The chunks a row of `k` bytes splits into: descending powers of two,
/// each at an offset that is a multiple of its size (`3 = 2 + 1`,
/// `7 = 4 + 2 + 1`).
fn chunks(k: usize) -> SmallVec<[(usize, usize); 4]> {
    let mut out = SmallVec::new();
    let mut o = 0;
    let mut s = 8;
    while o < k {
        while s > k - o {
            s /= 2;
        }
        out.push((o, s));
        o += s;
    }
    out
}

/// Scalar type of a chunk read into a vector register (a float load lands
/// there directly: `ldr d`/`ldr s`; `ldr h` for two bytes) and the
/// vector type whose lane it is.
fn chunk_tys(s: usize) -> (Type, Type) {
    match s {
        8 => (types::F64, types::F64X2),
        4 => (types::F32, types::F32X4),
        2 => (types::I16, types::I16X8),
        _ => (types::I8, types::I8X16),
    }
}

fn int_chunk_tys(s: usize) -> (Type, Type) {
    match s {
        8 => (types::I64, types::I64X2),
        4 => (types::I32, types::I32X4),
        2 => (types::I16, types::I16X8),
        _ => (types::I8, types::I8X16),
    }
}

/// The `k` bytes at `base + off` in the low lanes of an `i8x16`; the
/// first chunk zeroes the rest, later chunks go into their lanes.
fn load_row(c: &mut FuncCursor, base: Value, off: i64, k: usize) -> Value {
    let le = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
    let lf = MemFlagsData::new()
        .with_notrap()
        .with_endianness(cranelift_codegen::ir::Endianness::Little);
    let mut v: Option<Value> = None;
    for (o, s) in chunks(k) {
        let at = i32::try_from(off + o as i64).unwrap_or(0);
        v = Some(match v {
            None => {
                let (st, vt) = chunk_tys(s);
                let x = c.ins().load(st, lf, base, at);
                let sv = c.ins().scalar_to_vector(vt, x);
                if vt == types::I8X16 { sv } else { c.ins().bitcast(types::I8X16, le, sv) }
            }
            Some(v) => {
                let (st, vt) = int_chunk_tys(s);
                let x = c.ins().load(st, lf, base, at);
                let w = if vt == types::I8X16 { v } else { c.ins().bitcast(vt, le, v) };
                let w = c.ins().insertlane(w, x, (o / s) as u8);
                if vt == types::I8X16 { w } else { c.ins().bitcast(types::I8X16, le, w) }
            }
        });
    }
    v.unwrap()
}

/// Store the low `k` lanes of the `i8x16` `r` to `base + off`.
fn store_row(c: &mut FuncCursor, r: Value, base: Value, off: i64, k: usize, sf: MemFlagsData) {
    let le = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
    for (o, s) in chunks(k) {
        let at = i32::try_from(off + o as i64).unwrap_or(0);
        // Lane 0 of a float view stores from the vector register (`str s`).
        let (_, vt) = if o == 0 && s >= 4 { chunk_tys(s) } else { int_chunk_tys(s) };
        let w = if vt == types::I8X16 { r } else { c.ins().bitcast(vt, le, r) };
        let x = c.ins().extractlane(w, (o / s) as u8);
        c.ins().store(sf, x, base, at);
    }
}

fn apply(func: &mut Function, lp: &AccLoop, p: Plan) {
    let k = p.stores.len();
    let h = lp.h;
    // New vector params first: the tree reads them.
    let mut pv: FxHashMap<usize, Value> = FxHashMap::default();
    for (n, nd) in p.nodes.iter().enumerate() {
        if matches!(nd.kind, Kind::Param { .. }) {
            pv.insert(n, func.dfg.append_block_param(h, vec_ty(nd.ty)));
        }
    }
    let mut val: Vec<Option<Value>> = vec![None; p.nodes.len()];
    {
        let mut c = FuncCursor::new(func).at_inst(p.emit);
        for n in 0..p.nodes.len() {
            let nd = p.nodes[n].clone();
            let vt = vec_ty(nd.ty);
            let v = match &nd.kind {
                Kind::Param { .. } => pv[&n],
                Kind::Const => lane_vec(&mut c, vt, &nd.lanes),
                Kind::Load { base, off } => {
                    let b8 = load_row(&mut c, *base, *off, k);
                    widen(&mut c, b8, types::I8, nd.ty, false)
                }
                Kind::Op { op, cc, args } => {
                    let a: SmallVec<[Value; 3]> = args.iter().map(|&q| val[q].unwrap()).collect();
                    let aty = |q: usize| p.nodes[args[q]].ty;
                    match op {
                        Opcode::Icmp => c.ins().icmp(cc.unwrap(), a[0], a[1]),
                        Opcode::Select => {
                            // The condition is an `icmp` node: its lanes are
                            // masks as wide as its operands.
                            let Kind::Op { args: cargs, .. } = &p.nodes[args[0]].kind else { unreachable!() };
                            let mty = p.nodes[cargs[0]].ty;
                            let m = remask(&mut c, a[0], mty, nd.ty);
                            c.ins().bitselect(m, a[1], a[2])
                        }
                        Opcode::Uextend => widen(&mut c, a[0], aty(0), nd.ty, false),
                        Opcode::Sextend => widen(&mut c, a[0], aty(0), nd.ty, true),
                        Opcode::Ireduce => narrow(&mut c, a[0], aty(0), nd.ty),
                        Opcode::Iabs => c.ins().iabs(a[0]),
                        Opcode::Iadd => c.ins().iadd(a[0], a[1]),
                        Opcode::Isub => c.ins().isub(a[0], a[1]),
                        Opcode::Imul => c.ins().imul(a[0], a[1]),
                        Opcode::Band => c.ins().band(a[0], a[1]),
                        Opcode::Bor => c.ins().bor(a[0], a[1]),
                        Opcode::Bxor => c.ins().bxor(a[0], a[1]),
                        Opcode::Smin => c.ins().smin(a[0], a[1]),
                        Opcode::Smax => c.ins().smax(a[0], a[1]),
                        Opcode::Umin => c.ins().umin(a[0], a[1]),
                        Opcode::Umax => c.ins().umax(a[0], a[1]),
                        _ => unreachable!("slprec op {op}"),
                    }
                }
            };
            val[n] = Some(v);
        }
        let r = val[p.root].unwrap();
        let sf = MemFlagsData::new()
            .with_notrap()
            .with_alias_region(p.flags.alias_region())
            .with_endianness(cranelift_codegen::ir::Endianness::Little);
        store_row(&mut c, r, p.base, p.off, k, sf);
    }
    // Edges: entry vectors from the lanes' initial values, back-edge vectors
    // from the tree, then drop the scalar lanes' params and slots.
    let mut drop: FxHashSet<usize> = FxHashSet::default();
    let mut groups: Vec<(SmallVec<[usize; 8]>, Type, usize)> = Vec::new();
    for nd in &p.nodes {
        if let Kind::Param { idx, back } = &nd.kind {
            drop.extend(idx.iter().copied());
            groups.push((idx.clone(), nd.ty, back.unwrap()));
        }
    }
    for &ei in &lp.entries {
        let mut args = edge_args(func, ei, h).unwrap();
        let mut c = FuncCursor::new(func).at_inst(ei);
        for (idx, ty, _) in &groups {
            let lanes: Vec<Value> = idx
                .iter()
                .map(|&q| match args[q] {
                    BlockArg::Value(v) => v,
                    _ => unreachable!("slprec entry arg"),
                })
                .collect();
            let v = lane_vec(&mut c, vec_ty(*ty), &lanes);
            args.push(BlockArg::Value(v));
        }
        set_edge_args(func, ei, h, args);
    }
    {
        let mut args = edge_args(func, lp.latch, h).unwrap();
        for (_, _, back) in &groups {
            args.push(BlockArg::Value(val[*back].unwrap()));
        }
        set_edge_args(func, lp.latch, h, args);
    }
    let old: Vec<Value> = func.dfg.detach_block_params(h).as_slice(&func.dfg.value_lists).to_vec();
    for (q, &v) in old.iter().enumerate() {
        if drop.contains(&q) {
            continue;
        }
        let vty = func.dfg.value_type(v);
        let nv = func.dfg.append_block_param(h, vty);
        func.dfg.change_to_alias(v, nv);
    }
    let mut edges: Vec<Inst> = lp.entries.clone();
    edges.push(lp.latch);
    for e in edges {
        let args: Vec<BlockArg> = edge_args(func, e, h)
            .unwrap()
            .into_iter()
            .enumerate()
            .filter(|(q, _)| !drop.contains(q))
            .map(|(_, a)| a)
            .collect();
        set_edge_args(func, e, h, args);
    }
    for &s in &p.stores {
        func.layout.remove_inst(s);
    }
    // Every tree inst sits in the body block and is read only by the tree
    // (checked in `plan`): reverse layout order removes users first.
    if let Some(b) = p.body {
        let dead: Vec<Inst> = func
            .layout
            .block_insts(b)
            .filter(|i| p.insts.contains(i))
            .collect();
        for &i in dead.iter().rev() {
            func.layout.remove_inst(i);
        }
    }
}

/// Stores of one byte each in `b`, grouped by base into runs of `k`
/// consecutive offsets (lowest first).
fn store_runs(func: &Function, b: Block) -> Vec<Vec<Inst>> {
    let mut by: FxHashMap<Value, Vec<(i64, Inst)>> = FxHashMap::default();
    for i in func.layout.block_insts(b) {
        let InstructionData::Store { opcode: Opcode::Store, args, flags, offset } = func.dfg.insts[i] else {
            continue;
        };
        if func.dfg.value_type(args[0]) != types::I8 || !func.dfg.mem_flags[flags].notrap() {
            continue;
        }
        let (bb, o) = base_off(func, args[1]);
        by.entry(bb).or_default().push((o + i64::from(i32::from(offset)), i));
    }
    let mut out = Vec::new();
    let mut keys: Vec<Value> = by.keys().copied().collect();
    keys.sort();
    for bb in keys {
        let mut v = by.remove(&bb).unwrap();
        v.sort_by_key(|x| x.0);
        v.dedup_by_key(|x| x.0);
        let mut s = 0;
        while s < v.len() {
            let mut e = s + 1;
            while e < v.len() && v[e].0 == v[e - 1].0 + 1 {
                e += 1;
            }
            let mut q = s;
            while q < e {
                let k = (e - q).min(8);
                if k < 3 {
                    break;
                }
                out.push(v[q..q + k].iter().map(|x| x.1).collect());
                q += k;
            }
            s = e;
        }
    }
    out
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
) -> usize {
    if !simd {
        return 0;
    }
    let loops = {
        let (cfg, dt) = an.cfg_dt(func);
        acc_loops(func, cfg, dt)
    };
    if loops.is_empty() {
        return 0;
    }
    let mut n = 0;
    for lp in &loops {
        let lb = match func.layout.inst_block(lp.latch) {
            Some(b) => b,
            None => continue,
        };
        // The body is the latch block (and the header, which may be it).
        if lp.body.len() > 2 || !lp.body.contains(&lb) {
            continue;
        }
        for _ in 0..4 {
            if n >= 8 {
                return n;
            }
            let runs = store_runs(func, lb);
            if runs.is_empty() {
                break;
            }
            let ps = loadfwd::param_src(func);
            let us = an.uses(func);
            let mut done = false;
            for r in runs {
                if !pliron_cfg::bisect("slprec") {
                    continue;
                }
                let Some(p) = plan(func, &*us, na, &ps, lp, lb, &r) else { continue };
                tracing::debug!(target: "pliron::slprec", "slprec: {} lanes at {lb} (header {})", r.len(), lp.h);
                apply(func, lp, p);
                func.dfg.resolve_all_aliases();
                an.invalidate(func);
                n += 1;
                done = true;
                break;
            }
            if !done {
                break;
            }
        }
    }
    n
}
