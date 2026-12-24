//! Object-field loop versioning (the SmallVec spill-test shape).
//!
//! A mutable contiguous container whose inline and heap representations
//! share one object layout re-tests its capacity field in loop bodies:
//! `load obj+C; icmp uge cap, K; brif` chooses between the heap arm and
//! the inline arm. The test is invariant in a loop that never restructures
//! the container, but the inline arm's stores overlap the very bytes the
//! heap arm reads as its pointer/length fields, so ordinary licm cannot
//! hoist the load. This pass proves the confined shape once, emits a
//! pre-loop guard (spilled capacity plus disjoint heap/object byte spans),
//! and clones the loop. The fast clone folds the spill tests to their
//! heap arm; the original loop is byte-for-byte the slow version.
//!
//! This is deliberately a narrow, sound subset: a single-entry loop, an
//! entry-param rustc-`noalias` object with a nonzero writable `deref`
//! extent, word-sized elements, the two-block control-flow join shape, no
//! non-trapping calls in the loop, and no store that can be a structural
//! object write outside the recognized digit-store merge. Digit stores are
//! narrower still: the address must be exactly the representation base plus
//! `idx * elem_bytes`, and the store must be dominated by the in-bounds edge
//! of a strict unsigned `idx < len` check of that same SSA index. Running
//! pointers, selected/zapped addresses, `idx + 1`/end-index checks,
//! transitive bounds chains, nonzero address immediates, and relational
//! nested-loop affine shapes (including montgomery's diagonal `i + j`
//! stores) are rejected rather than half-proved. It is opt-in
//! (`PLIRON_LOOPVERSION=1`) while the cost/benefit is measured.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode,
    Type, Value, ValueDef, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::bcheck;
use crate::loadfwd::{self, Root};
use crate::target::Target;
use crate::vmap::VMap;

const MAX_LOOPS: usize = 16;
const MAX_VERSIONS: usize = 2;
const MAX_BODY_INSTS: usize = 512;
const MAX_ESCAPING: usize = 16;
const MAX_OUT_USES: usize = 64;

#[derive(Clone, Copy)]
struct Edge {
    inst: Inst,
    slot: usize,
}

fn def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.resolved_value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(b, _) => Some(b),
        ValueDef::Union(..) => None,
    }
}

fn edges_to(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Vec<Edge> {
    let mut out = Vec::new();
    for p in cfg.pred_iter(h) {
        for (slot, bc) in func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            if bc.block(&func.dfg.value_lists) == h {
                out.push(Edge { inst: p.inst, slot });
            }
        }
    }
    out
}

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.resolved_value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

fn wide_iconst(pos: &mut FuncCursor, t: Type, k: i64) -> Value {
    if t == types::I128 {
        let lo = pos.ins().iconst(types::I64, k);
        let hi = pos.ins().iconst(types::I64, k >> 63);
        return pos.ins().iconcat(lo, hi);
    }
    if t.bits() < 64 {
        let mask = (1i64 << t.bits()) - 1;
        return pos.ins().iconst(t, k & mask);
    }
    pos.ins().iconst(t, k)
}

/// `(root, byte offset)` when `v` is a concrete constant-offset use of a
/// value root. `concrete` peels the param aliases and constant `iadd`s;
/// the load/store immediate is added by the caller.
fn concrete_off(func: &Function, ps: &VMap<Value>, v: Value, imm: i64) -> Option<(Value, i64)> {
    let (r, k) = loadfwd::concrete(func, ps, v);
    match r {
        Root::V(x) => Some((x, k.wrapping_add(imm))),
        Root::S(_) => None,
    }
}

fn load_obj_field(
    func: &Function,
    ps: &VMap<Value>,
    i: Inst,
) -> Option<(Value, i64, Value)> {
    let InstructionData::Load {
        opcode: Opcode::Load,
        arg,
        offset,
        ..
    } = func.dfg.insts[i]
    else {
        return None;
    };
    if !loadfwd::notrap(func, i) {
        return None;
    }
    let (root, off) = concrete_off(func, ps, arg, i64::from(i32::from(offset)))?;
    Some((root, off, func.dfg.first_result(i)))
}

fn jump_dest_args(func: &Function, b: Block) -> Option<(Block, Vec<Value>)> {
    let t = func.layout.last_inst(b)?;
    if !matches!(func.dfg.insts[t], InstructionData::Jump { .. }) {
        return None;
    }
    let bc = *func.dfg.insts[t]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .first()?;
    let dst = bc.block(&func.dfg.value_lists);
    let mut args = Vec::new();
    for a in bc.args(&func.dfg.value_lists) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        args.push(func.dfg.resolve_aliases(v));
    }
    Some((dst, args))
}


/// Which object field does `v` load, including through the control-flow
/// join params the real montgomery shape uses? Every non-self in-edge of a
/// param must be a load of the same field of the same object. This is not
/// a uniform-value relation: each edge may reload the field, and the loop
/// write-confinement proof below is what makes those loads equal.
fn field_of_value(
    func: &Function,
    pf: &crate::proots::Facts,
    field_loads: &FxHashMap<Value, (Value, i64)>,
    v: Value,
    depth: usize,
) -> Option<(Value, i64)> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(&x) = field_loads.get(&v) {
        return Some(x);
    }
    if depth >= 8 || !matches!(func.dfg.resolved_value_def(v), ValueDef::Param(..)) {
        return None;
    }
    let edges = pf.detail.get(&v)?;
    if edges.is_empty() {
        return None;
    }
    let mut out = None;
    for &(_, _, _, a) in edges {
        let x = field_of_value(func, pf, field_loads, a, depth + 1)?;
        match out {
            None => out = Some(x),
            Some(y) if y == x => {}
            Some(_) => return None,
        }
    }
    out
}

#[derive(Clone, Copy)]
struct CapTest {
    cmp: Value,
    brif: Inst,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    obj: Value,
    cap_off: i64,
    ptr_off: i64,
    len_off: i64,
    inline_off: i64,
    inline_cap: i64,
    elem_bytes: u64,
    obj_bytes: u64,
}

struct Candidate {
    layout: Layout,
    tests: Vec<CapTest>,
    heap_loads: FxHashSet<Value>,
}

/// Read the two destination arms of one spill-test branch as the exact
/// smallvec control-flow shape:
///
/// false (inline) arm: `jump join(obj+I, obj+C)`
/// true  (heap) arm:   `p = load obj+P; jump join(p, obj+L)`
///
/// The first join input is the digit base, the second the length-field
/// address. `C` is both capacity and inline length in this representation;
/// the heap length offset `L` is discovered rather than assumed to be either
/// the pointer or inline-data offset. `C - I` is the inline storage bytes
/// and `K - 1` the inline element count, which derives the element size
/// structurally instead of hardcoding SmallVec's offsets.
fn discover_layout(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    field_loads: &FxHashMap<Value, (Value, i64)>,
    target: &Target,
    tests: &[CapTest],
    obj: Value,
    cap_off: i64,
    k: i64,
    obj_bytes: u64,
    deref: &FxHashMap<Value, (u64, bool)>,
) -> Option<Layout> {
    let _ = deref;
    let ptr_ty = crate::target::ptr_type(target);
    if k < 2 || k > 64 {
        return None;
    }
    for t in tests {
        let tb = func.layout.inst_block(t.brif)?;
        let InstructionData::Brif { .. } = func.dfg.insts[t.brif] else {
            continue;
        };
        let dests = func.dfg.insts[t.brif]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        if dests.len() != 2 {
            continue;
        }
        let heap_arm = dests[0].block(&func.dfg.value_lists);
        let inline_arm = dests[1].block(&func.dfg.value_lists);
        if heap_arm == inline_arm || heap_arm == tb || inline_arm == tb {
            continue;
        }
        let Some((hj, hargs)) = jump_dest_args(func, heap_arm) else {
            continue;
        };
        let Some((ij, iargs)) = jump_dest_args(func, inline_arm) else {
            continue;
        };
        if hj != ij || hargs.len() != iargs.len() || hargs.len() < 2 {
            continue;
        }
        // The join usually carries loop state besides the two container
        // fields. Scan argument positions rather than requiring the bare
        // two-param diamond: at one position the inline arm passes the
        // inline storage address and the heap arm the loaded heap pointer;
        // at another the inline arm passes the capacity/inline-length
        // field address and the heap arm the heap-length field address.
        let mut found = None;
        'positions: for data_slot in 0..hargs.len() {
            for len_slot in 0..hargs.len() {
                if len_slot == data_slot {
                    continue;
                }
                let Some((iro, inline_off)) = concrete_off(func, ps, iargs[data_slot], 0) else {
                    continue;
                };
                let Some((lro, ilen_off)) = concrete_off(func, ps, iargs[len_slot], 0) else {
                    continue;
                };
                if iro != obj || lro != obj || ilen_off != cap_off || inline_off >= cap_off || inline_off < 0 {
                    continue;
                }
                let Some((hlen_ro, len_off)) = concrete_off(func, ps, hargs[len_slot], 0) else {
                    continue;
                };
                if hlen_ro != obj || len_off < 0 || len_off >= cap_off {
                    continue;
                }
                // The heap data input is the result of a notrap load of the
                // pointer field in the true arm.
                let ptr_in = func.dfg.resolve_aliases(hargs[data_slot]);
                let mut ptr_off = None;
                for i in func.layout.block_insts(heap_arm) {
                    let Some((r, off, res)) = load_obj_field(func, ps, i) else {
                        continue;
                    };
                    if r == obj && func.dfg.resolve_aliases(res) == ptr_in && func.dfg.value_type(res) == ptr_ty {
                        ptr_off = Some(off);
                    }
                }
                if ptr_off.is_none() {
                    // Later montgomery diamonds reuse an already selected
                    // base through another join instead of reloading it in
                    // this arm. Follow the join/provenance decomposition and
                    // accept any direct load of one object field as the heap
                    // pointer source; `heap_loads` below then confines the
                    // digit stores to the same field.
                    for &(r, _, _) in &loadfwd::addr_arms(func, ps, pf, &mut |_, _| None, ptr_in) {
                        let Root::V(x) = r else {
                            continue;
                        };
                        if let Some(&(or, off)) = field_loads.get(&func.dfg.resolve_aliases(x))
                            && or == obj
                            && func.dfg.value_type(x) == ptr_ty
                        {
                            ptr_off = Some(off);
                            break;
                        }
                    }
                }
                if let Some(ptr_off) = ptr_off {
                    found = Some((inline_off, len_off, ptr_off));
                    break 'positions;
                }
            }
        }
        let Some((inline_off, len_off, ptr_off)) = found else {
            continue;
        };
        let bytes = cap_off.checked_sub(inline_off)?;
        if bytes <= 0 || bytes % (k - 1) != 0 {
            continue;
        }
        let elem_bytes = (bytes / (k - 1)) as u64;
        if elem_bytes != target.word_bytes() {
            // The validated shape is a word-digit SmallVec (montgomery).
            // Other element widths need a separate confinement proof.
            continue;
        }
        let end = cap_off.checked_add(ptr_ty.bytes() as i64)?;
        if end < 0 || end as u64 > obj_bytes {
            continue;
        }
        for off in [ptr_off, len_off, inline_off] {
            let e = off.checked_add(ptr_ty.bytes() as i64)?;
            if off < 0 || e < 0 || e as u64 > obj_bytes {
                return None;
            }
        }
        return Some(Layout {
            obj,
            cap_off,
            ptr_off,
            len_off,
            inline_off,
            inline_cap: k,
            elem_bytes,
            obj_bytes,
        });
    }
    None
}

/// Function-local proof that `obj`'s provenance never leaves SSA tracking:
/// no store, call operand, return, or opaque operation can have planted a
/// copy of it in memory. This is the same taint/escape model licm uses for
/// shelter: an escape can invalidate the proof only when its block can reach
/// the loop header. Otherwise a load in the loop cannot have observed it.
fn sheltered_obj_prov(
    func: &Function,
    cfg: &ControlFlowGraph,
    pf: &crate::proots::Facts,
    obj: Value,
    h: Block,
    nocap: &FxHashMap<(Inst, u32), u64>,
) -> Option<loadfwd::ProvEsc> {
    let cands: FxHashSet<Value> = [obj].into_iter().collect();
    let pe = loadfwd::provescapes(func, &cands, pf, nocap, None)?;
    let &bit = pe.bit.get(&obj)?;
    // Only an escape that can reach the loop header can make a load inside
    // the loop a covert copy. This is licm's shelter reachability rule: the
    // body itself plus every backward-reachable ancestor. Escapes after the
    // loop (and not around an outer backedge) cannot travel backwards in
    // time, so they do not invalidate the proof for this loop.
    let mut reachers: FxHashSet<Block> = [h].into_iter().collect();
    let mut stack = vec![h];
    while let Some(b) = stack.pop() {
        for p in cfg.pred_iter(b) {
            if reachers.insert(p.block) {
                stack.push(p.block);
            }
        }
    }
    if pe.esc.iter().any(|(&b, &m)| m & bit != 0 && reachers.contains(&b)) {
        return None;
    }
    Some(pe)
}

/// Is `x` free of `obj` provenance under the whole-function shelter proof?
/// Missing taint means clean: loads and calls launder provenance precisely
/// because the zero-escape premise says memory cannot contain `obj`.
fn prov_clean(pe: &loadfwd::ProvEsc, obj: Value, x: Value) -> bool {
    let Some(&bit) = pe.bit.get(&obj) else {
        return false;
    };
    pe.taint.get(&x).is_none_or(|&m| m & bit == 0)
}

/// Conservatively clean address root: it cannot be a covert copy of the
/// versioned object. Other rustc-`noalias` entry params are disjoint by
/// the caller contract; constants/symbols/frame bases carry no parameter
/// provenance.
///
/// Arithmetic is *not* inherently clean. `imul obj, 1` is the object
/// pointer bit-for-bit. Multiplies and shifts appear here only because
/// `addr_arms` treats both operands of a variable `iadd` as possible
/// pointer bases; in the digit shape one of them is really the integer
/// index scale. Accept that interpretation only when the whole-function
/// provenance shelter exists and the arithmetic result is untainted by the
/// object. Anything else remains unknown and rejects the loop.
fn clean_root(
    func: &Function,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    obj: Value,
    heap_loads: &FxHashSet<Value>,
    prov: Option<&loadfwd::ProvEsc>,
    x: Value,
) -> bool {
    let x = func.dfg.resolve_aliases(x);
    if heap_loads.contains(&x) {
        return true;
    }
    if x != obj && noalias.contains(&x) && !scoped_na.contains(&x) {
        return true;
    }
    let Some(i) = func.dfg.value_def(x).inst() else {
        return false;
    };
    match func.dfg.insts[i].opcode() {
        Opcode::Iconst
        | Opcode::SymbolValue
        | Opcode::FuncAddr
        | Opcode::StackAddr
        | Opcode::GetStackPointer
        | Opcode::GetReturnAddress => true,
        Opcode::Imul | Opcode::Ishl => prov.is_some_and(|pe| prov_clean(pe, obj, x)),
        _ => false,
    }
}

/// A trapping cold panic call is the one call shape inside montgomery's
/// multiplication loops. It cannot return to observe or mutate the loop
/// state; the trapping instruction is the very next instruction.
fn cold_trap_call(func: &Function, i: Inst) -> bool {
    let Some(b) = func.layout.inst_block(i) else {
        return false;
    };
    if !func.layout.is_cold(b) {
        return false;
    }
    let mut it = func.layout.block_insts(b);
    it.find(|&x| x == i);
    it.next().is_some_and(|n| func.dfg.insts[n].opcode() == Opcode::Trap)
}

/// Is `base` exactly the representation base (or a pure heap-base load)
/// and nothing else? The accepted object arm is exactly the inline storage
/// base; accepted heap arms are exactly offset zero from an in-loop load of
/// the pointer field. Any other alternative makes the address shape
/// unknown and rejects the store.
fn exact_rep_base(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    layout: Layout,
    heap_loads: &FxHashSet<Value>,
    base: Value,
) -> bool {
    let arms = loadfwd::addr_arms(func, ps, pf, &mut |_, _| None, base);
    let mut has_heap = false;
    for &(r, lo, hi) in &arms {
        let Root::V(x) = r else {
            return false;
        };
        let x = func.dfg.resolve_aliases(x);
        if x == layout.obj {
            if lo != layout.inline_off || hi != layout.inline_off {
                return false;
            }
        } else if heap_loads.contains(&x) {
            if lo != 0 || hi != 0 {
                return false;
            }
            has_heap = true;
        } else {
            return false;
        }
    }
    has_heap
}

/// Exact object offsets that can feed a length-field load address. The
/// representation join has two object alternatives: the inline length in
/// the capacity slot and the heap length field. Unlike `addr_arms`' merged
/// inclusive range, this per-edge recursion rejects any third/unknown
/// alternative. It is intentionally small: params are the control-flow
/// join shape; selects and richer arithmetic are rejected.
fn len_addr_offsets(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    obj: Value,
    v: Value,
    depth: usize,
) -> Option<Vec<i64>> {
    let v = func.dfg.resolve_aliases(v);
    if let Some((r, off)) = concrete_off(func, ps, v, 0)
        && r == obj
    {
        return Some(vec![off]);
    }
    if depth >= 8 || !matches!(func.dfg.resolved_value_def(v), ValueDef::Param(..)) {
        return None;
    }
    let edges = pf.detail.get(&v)?;
    if edges.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for &(_, _, _, a) in edges {
        for off in len_addr_offsets(func, ps, pf, obj, a, depth + 1)? {
            if !out.contains(&off) {
                out.push(off);
            }
        }
    }
    Some(out)
}

/// Length-field loads in the loop, including the usual control-flow join
/// shape. Shared by the strict and the diagonal digit-store proofs.
fn len_loads_of(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    body: &FxHashSet<Block>,
    layout: Layout,
) -> FxHashSet<Value> {
    let mut len_loads = FxHashSet::default();
    for &b in body {
        for i in func.layout.block_insts(b) {
            if let Some((r, off, res)) = load_obj_field(func, ps, i)
                && r == layout.obj
                && off == layout.len_off
            {
                len_loads.insert(func.dfg.resolve_aliases(res));
                continue;
            }
            if let InstructionData::Load { opcode: Opcode::Load, arg, .. } = func.dfg.insts[i]
                && loadfwd::notrap(func, i)
                && len_addr_offsets(func, ps, pf, layout.obj, arg, 0).is_some_and(|offs| {
                    offs.contains(&layout.len_off)
                        && offs.iter().all(|&off| off == layout.len_off || off == layout.cap_off)
                })
            {
                len_loads.insert(func.dfg.resolve_aliases(func.dfg.first_result(i)));
            }
        }
    }
    len_loads
}

/// Does a body brif on `cmp` have the edge where the condition is
/// `want_true` dominate (or equal) `store_b`? Slot 0 of a brif is the
/// condition-true arm.
fn cmp_edge_dominates(
    func: &Function,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    cmp: Value,
    want_true: bool,
    store_b: Block,
) -> bool {
    for &bb in body {
        let Some(t) = func.layout.last_inst(bb) else {
            continue;
        };
        let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
            continue;
        };
        if func.dfg.resolve_aliases(arg) != cmp {
            continue;
        }
        let dests = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let slot = if want_true { 0 } else { 1 };
        if let Some(bc) = dests.get(slot) {
            let safe = bc.block(&func.dfg.value_lists);
            if safe == store_b || dt.block_dominates(safe, store_b) {
                return true;
            }
        }
    }
    false
}

fn ub_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOOPVERSION_UB", "1"));
    *ON
}

/// Exact integer upper bound of a machine value as a linear form
/// `k + sum(coef * leaf)` over machine leaf values, coefficients positive.
/// Soundness of each step relies only on wrapping arithmetic being unable
/// to *increase* a result: `(a + b) mod 2^W <= a + b`, `(a * c) mod 2^W
/// <= a * c` for positive `c`, and `ushr` being exact floor division of a
/// smaller-or-equal operand. The one equality fact is the ring collapse
/// `isub(iadd(X, Y), X) = Y` — machine-bit equality, hence integer
/// equality. Anything else leafs out at the value itself (`v <= v`),
/// which is sound but useless; the diagonal proof below needs the chain
/// that collapses to a single leaf. All arithmetic is checked: an
/// overflowed coefficient is no bound.
fn exact_ub(func: &Function, pf: &crate::proots::Facts, v: Value, depth: u32) -> Option<crate::ivptr::Lin> {
    use crate::ivptr::Lin;
    if depth > 8 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(k) = iconst(func, v) {
        if k >= 0 {
            return Some(Lin { k, t: Vec::new() });
        }
        return None;
    }
    let leaf = || Some(Lin { k: 0, t: vec![(v, 1)] });
    let add = |a: &Lin, b: &Lin| -> Option<Lin> {
        let mut t = a.t.clone();
        for &(l, c) in &b.t {
            match t.iter_mut().find(|(l2, _)| *l2 == l) {
                Some(e) => e.1 = e.1.checked_add(c)?,
                None => t.push((l, c)),
            }
        }
        if t.iter().any(|&(_, c)| c <= 0) {
            return None;
        }
        Some(Lin { k: a.k.checked_add(b.k)?, t })
    };
    let scale = |a: &Lin, c: i64| -> Option<Lin> {
        if c <= 0 {
            return None;
        }
        let mut out = Lin { k: a.k.checked_mul(c)?, t: Vec::new() };
        for &(l, x) in &a.t {
            out.t.push((l, x.checked_mul(c)?));
        }
        Some(out)
    };
    // A control-flow min param: `brif ult(x, y), join(x), join(y)` with the
    // true arm passing x and the false arm y. On the true edge x < y and the
    // param is x; on the false edge y <= x and the param is y — either way
    // the param is at most each input. `pf.detail` lists every non-self
    // in-edge; requiring both edges of one brif (and nothing else) keeps
    // self-carry and third-edge cases out.
    let min_inputs = |v: Value| -> Option<Vec<Value>> {
        let det = pf.detail.get(&v)?;
        if det.len() != 2 || det[0].0 != det[1].0 || det[0].2 != det[1].2 || det[0].1 == det[1].1 {
            return None;
        }
        let inst = det[0].0;
        let InstructionData::Brif { arg, .. } = func.dfg.insts[inst] else {
            return None;
        };
        let ci = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()?;
        let InstructionData::IntCompare { cond: IntCC::UnsignedLessThan, args: cargs, .. } = func.dfg.insts[ci] else {
            return None;
        };
        let (x, y) = (func.dfg.resolve_aliases(cargs[0]), func.dfg.resolve_aliases(cargs[1]));
        let mut ins = Vec::new();
        for &(_, slot, _, a) in det {
            let a = func.dfg.resolve_aliases(a);
            if slot == 0 && a == x {
                ins.push(x);
            } else if slot == 1 && a == y {
                ins.push(y);
            }
        }
        (ins.len() == 2).then_some(ins)
    };
    let pick = |cands: Vec<Option<Lin>>, leaf: &dyn Fn() -> Option<Lin>| -> Option<Lin> {
        // All candidates bound the value; prefer the single-leaf form the
        // diagonal proof needs, then the fewest terms.
        let mut best: Option<Lin> = None;
        for u in cands.into_iter().flatten() {
            let better = match (&best, &u) {
                (None, _) => true,
                (Some(b), u) if u.t.len() < b.t.len() => true,
                _ => false,
            };
            if better {
                best = Some(u);
            }
        }
        best.or_else(leaf)
    };
    match func.dfg.value_def(v) {
        ValueDef::Param(..) => {
            if let Some(ins) = min_inputs(v) {
                let cands: Vec<Option<Lin>> = ins.iter().map(|&w| exact_ub(func, pf, w, depth + 1)).collect();
                return pick(cands, &leaf);
            }
            leaf()
        }
        ValueDef::Union(..) => leaf(),
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                let a = exact_ub(func, pf, args[0], depth + 1)?;
                let b = exact_ub(func, pf, args[1], depth + 1)?;
                add(&a, &b)
            }
            InstructionData::Binary { opcode: Opcode::Isub, args } => {
                // Ring collapse only: `isub(iadd(P, Q), P) = Q` bit-exact.
                let (x, y) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
                if let Some(xi) = func.dfg.value_def(x).inst()
                    && let InstructionData::Binary { opcode: Opcode::Iadd, args: xy } = func.dfg.insts[xi]
                {
                    let (p, q) = (func.dfg.resolve_aliases(xy[0]), func.dfg.resolve_aliases(xy[1]));
                    if p == y {
                        return exact_ub(func, pf, q, depth + 1);
                    }
                    if q == y {
                        return exact_ub(func, pf, p, depth + 1);
                    }
                }
                leaf()
            }
            InstructionData::Binary { opcode: Opcode::Imul, args } => {
                let (x, c) = if let Some(c) = iconst(func, args[1]) {
                    (args[0], c)
                } else if let Some(c) = iconst(func, args[0]) {
                    (args[1], c)
                } else {
                    return leaf();
                };
                if !(1..=4096).contains(&c) {
                    return leaf();
                }
                scale(&exact_ub(func, pf, x, depth + 1)?, c)
            }
            InstructionData::Binary { opcode: Opcode::Ushr, args } => {
                let Some(c) = iconst(func, args[1]) else {
                    return leaf();
                };
                if !(0..63).contains(&c) {
                    return leaf();
                }
                let d = 1i64 << c;
                let u = exact_ub(func, pf, args[0], depth + 1)?;
                // Exact floor division needs every term divisible: the form
                // is a sum of non-negative machine integers, so a fully
                // divisible form shifts down term by term.
                if u.k % d != 0 || u.t.iter().any(|&(_, x)| x % d != 0) {
                    return leaf();
                }
                let mut out = Lin { k: u.k / d, t: Vec::new() };
                for &(l, x) in &u.t {
                    out.t.push((l, x / d));
                }
                Some(out)
            }
            InstructionData::Binary { opcode: Opcode::Umin, args } => {
                let cands: Vec<Option<Lin>> = args.iter().map(|&w| exact_ub(func, pf, w, depth + 1)).collect();
                pick(cands, &leaf)
            }
            // `PLIRON_LOOPVERSION_UB`: `a & b` is at most each operand as
            // an unsigned machine integer. The egraph writes a slice length
            // recovered from its end pointer, `((p + n*8) - p) >> 3`, as
            // `n & (2^61 - 1)` (bit-exact); where an egraph ran ahead of this
            // pass (num-bigint-dig's `montgomery` under `PLIRON_EGSAFE_I128`)
            // the zip bound no longer collapsed to `n` and the loop stayed
            // unversioned.
            // `select (x <u y), x, y` (or `<=u`) is `min(x, y)`, at most each
            // input: the select form of the control-flow min above, which
            // `ifconv2` makes of that diamond.
            InstructionData::Ternary { opcode: Opcode::Select, args } if ub_on() => {
                let (c, a, b) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                    func.dfg.resolve_aliases(args[2]),
                );
                let is_min = func.dfg.value_def(c).inst().is_some_and(|ci| {
                    matches!(func.dfg.insts[ci], InstructionData::IntCompare {
                        cond: IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual, args: cargs, ..
                    } if func.dfg.resolve_aliases(cargs[0]) == a && func.dfg.resolve_aliases(cargs[1]) == b)
                });
                if !is_min {
                    return leaf();
                }
                let cands = vec![exact_ub(func, pf, a, depth + 1), exact_ub(func, pf, b, depth + 1)];
                pick(cands, &leaf)
            }
            // With a constant mask the other operand's bound is the one the
            // diagonal proof can use (the mask's is a bare constant).
            InstructionData::Binary { opcode: Opcode::Band, args } if ub_on() => {
                match (iconst(func, args[0]), iconst(func, args[1])) {
                    (None, Some(_)) => exact_ub(func, pf, args[0], depth + 1),
                    (Some(_), None) => exact_ub(func, pf, args[1], depth + 1),
                    _ => {
                        let cands: Vec<Option<Lin>> =
                            args.iter().map(|&w| exact_ub(func, pf, w, depth + 1)).collect();
                        pick(cands, &leaf)
                    }
                }
            }
            _ => leaf(),
        },
    }
}

/// The relational diagonal digit-store proof (montgomery's `z[i + j]`).
///
/// Accepted shape, exactly:
///
/// ```text
/// j < B                           ; unsigned, strict, dominates the store
/// B <= m                          ; exact-ub chain (zip min + ring collapse)
/// X = m + i                       ; iadd chain, PROVEN no-wrap by a
///                                 ; dominating machine fact X >= addend
/// X <= len                        ; unsigned, dominates the store
/// store.iN ..., repbase + i*N + j*N   ; N = elem_bytes, repbase exact
/// ```
///
/// Then the exact total index `i + j` satisfies `i + j < i + B <= i + m
/// = X <= len` in mathematical integers — every fact is a machine
/// comparison (exact) or a ring bit-equality — so the byte offset stays
/// inside the same heap span the strict proof uses, under the same
/// allocation frame. The select-of-zero address form ifconv produces
/// (`select c, addr, 0`) is peeled only when the true edge of a brif on
/// the very same condition dominates the store: on every execution that
/// reaches the store the select is its true arm.
#[allow(clippy::too_many_arguments)]
fn diag_len_guarded(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    layout: Layout,
    heap_loads: &FxHashSet<Value>,
    len_loads: &FxHashSet<Value>,
    store_i: Inst,
    store_b: Block,
) -> bool {
    let InstructionData::Store { args, offset, .. } = func.dfg.insts[store_i] else {
        return false;
    };
    if i32::from(offset) != 0 || u64::from(func.dfg.value_type(args[0]).bytes()) != layout.elem_bytes {
        return false;
    }
    let mut addr = func.dfg.resolve_aliases(args[1]);
    // Peel select-of-zero address layers.
    for _ in 0..4 {
        let Some(ai) = func.dfg.value_def(addr).inst() else {
            break;
        };
        let InstructionData::Ternary { opcode: Opcode::Select, args: sargs } = func.dfg.insts[ai] else {
            break;
        };
        if iconst(func, sargs[2]) != Some(0) {
            break;
        }
        let c = func.dfg.resolve_aliases(sargs[0]);
        if !cmp_edge_dominates(func, dt, body, c, true, store_b) {
            break;
        }
        addr = func.dfg.resolve_aliases(sargs[1]);
    }
    // addr = (repbase + i*N) + j*N by nested linear forms.
    let Some(lin1) = loadfwd::lin_form(func, addr) else {
        return false;
    };
    if lin1.scale != layout.elem_bytes as i64 || lin1.k != 0 {
        return false;
    }
    let Some(lin2) = loadfwd::lin_form(func, func.dfg.resolve_aliases(lin1.base)) else {
        return false;
    };
    if lin2.scale != layout.elem_bytes as i64 || lin2.k != 0 || !exact_rep_base(func, ps, pf, layout, heap_loads, lin2.base) {
        return false;
    }
    let iv_i = func.dfg.resolve_aliases(lin2.idx);
    let iv_j = func.dfg.resolve_aliases(lin1.idx);
    if iv_i == iv_j {
        return false;
    }

    // `icmp ult j, B` whose true arm dominates the store; the exact upper
    // bound of B must collapse to a single leaf `m`.
    for &b in body {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: cargs } = func.dfg.insts[i] else {
                continue;
            };
            if cond != IntCC::UnsignedLessThan || func.dfg.resolve_aliases(cargs[0]) != iv_j {
                continue;
            }
            let cmp = func.dfg.first_result(i);
            if !cmp_edge_dominates(func, dt, body, cmp, true, store_b) {
                continue;
            }
            let bound = func.dfg.resolve_aliases(cargs[1]);
            let Some(ub) = exact_ub(func, pf, bound, 0) else {
                continue;
            };
            if ub.k != 0 || ub.t.len() != 1 || ub.t[0].1 != 1 {
                continue;
            }
            let m = ub.t[0].0;
            // `icmp ule X, len` dominating the store, where X's iadd chain
            // is exactly {m, i}, plus a dominating machine fact that X did
            // not wrap: machine(X) >= machine(addend) — a wrapped sum is
            // `exact - 2^W < addend` (exact < addend + 2^W since the other
            // addend is below 2^W), so `X >= addend` rules wrapping out.
            for &b2 in body {
                for i2 in func.layout.block_insts(b2) {
                    let InstructionData::IntCompare { opcode: Opcode::Icmp, cond: c2, args: cargs2 } = func.dfg.insts[i2] else {
                        continue;
                    };
                    if c2 != IntCC::UnsignedLessThanOrEqual || !len_loads.contains(&func.dfg.resolve_aliases(cargs2[1])) {
                        continue;
                    }
                    let cmp2 = func.dfg.first_result(i2);
                    if !cmp_edge_dominates(func, dt, body, cmp2, true, store_b) {
                        continue;
                    }
                    let x = func.dfg.resolve_aliases(cargs2[0]);
                    // Decompose X through iadds into its leaf multiset.
                    let mut leaves: Vec<Value> = Vec::new();
                    let mut stack = vec![x];
                    let mut ok = true;
                    while let Some(t) = stack.pop() {
                        let t = func.dfg.resolve_aliases(t);
                        if leaves.len() + stack.len() >= 8 {
                            ok = false;
                            break;
                        }
                        match func.dfg.value_def(t).inst() {
                            Some(ti) if matches!(func.dfg.insts[ti], InstructionData::Binary { opcode: Opcode::Iadd, .. }) => {
                                let InstructionData::Binary { args: aargs, .. } = func.dfg.insts[ti] else {
                                    unreachable!()
                                };
                                stack.push(aargs[0]);
                                stack.push(aargs[1]);
                            }
                            _ => leaves.push(t),
                        }
                    }
                    if !ok {
                        continue;
                    }
                    leaves.sort_unstable_by_key(|v| v.as_u32());
                    let mut want = vec![m, iv_i];
                    want.sort_unstable_by_key(|v| v.as_u32());
                    if leaves != want {
                        continue;
                    }
                    // The no-wrap fact for X against either addend.
                    let mut nowrap = false;
                    for &b3 in body {
                        for i3 in func.layout.block_insts(b3) {
                            let InstructionData::IntCompare { opcode: Opcode::Icmp, cond: c3, args: cargs3 } = func.dfg.insts[i3] else {
                                continue;
                            };
                            let (cx, ca) = (func.dfg.resolve_aliases(cargs3[0]), func.dfg.resolve_aliases(cargs3[1]));
                            if cx != x || (ca != iv_i && ca != m) {
                                continue;
                            }
                            let cmp3 = func.dfg.first_result(i3);
                            let dominated = match c3 {
                                // false arm of `X < a` means X >= a.
                                IntCC::UnsignedLessThan => cmp_edge_dominates(func, dt, body, cmp3, false, store_b),
                                // true arm of `X >= a`.
                                IntCC::UnsignedGreaterThanOrEqual => cmp_edge_dominates(func, dt, body, cmp3, true, store_b),
                                _ => false,
                            };
                            if dominated {
                                nowrap = true;
                                break;
                            }
                        }
                        if nowrap {
                            break;
                        }
                    }
                    if nowrap {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn len_guarded(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    layout: Layout,
    heap_loads: &FxHashSet<Value>,
    store_i: Inst,
    store_b: Block,
) -> bool {
    let len_loads = len_loads_of(func, ps, pf, body, layout);
    if strict_len_guarded(func, ps, pf, dt, body, layout, heap_loads, store_i, store_b) {
        return true;
    }
    diag_len_guarded(func, ps, pf, dt, body, layout, heap_loads, &len_loads, store_i, store_b)
}

/// The deliberately narrow digit-store bounds proof.
///
/// Accepted shape, exactly:
///
/// ```text
/// idx < len                       ; unsigned, strict
/// brif ..., in_bounds, ...        ; in_bounds dominates the store
/// store.iN  ..., base + idx*N     ; N = elem_bytes = store width
/// ```
///
/// `base` itself must decompose to only the representation base accepted
/// by the layout proof: exact inline-storage object arm and/or offset-zero
/// heap-pointer load arms. There is no affine slack: no `idx + 1`, no
/// transitive chain through another variable, no loop-carried or selected
/// running pointer, no nonzero addressing immediate, and no `<=` end-of-range
/// check. Those shapes can be correct in particular programs (montgomery's
/// diagonal loops are), but proving them requires relational nested-loop
/// arithmetic and no-wrap facts this pass does not have. Rejecting them is
/// the soundness/conservatism trade this pass is deliberately making.
fn strict_len_guarded(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    layout: Layout,
    heap_loads: &FxHashSet<Value>,
    store_i: Inst,
    store_b: Block,
) -> bool {
    let InstructionData::Store { args, offset, .. } = func.dfg.insts[store_i] else {
        return false;
    };
    if i32::from(offset) != 0 || u64::from(func.dfg.value_type(args[0]).bytes()) != layout.elem_bytes {
        return false;
    }
    let Some(lin) = loadfwd::lin_form(func, args[1]) else {
        return false;
    };
    if lin.scale != layout.elem_bytes as i64
        || lin.k != 0
        || !exact_rep_base(func, ps, pf, layout, heap_loads, lin.base)
    {
        return false;
    }
    let idx = func.dfg.resolve_aliases(lin.idx);
    let len_loads = len_loads_of(func, ps, pf, body, layout);

    // Find `icmp ult idx, len` whose true arm dominates the store. This is
    // intentionally not a general inequality engine: the checked index must
    // be the same SSA value `lin_form` proved is scaled into the address.
    for &b in body {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args: cargs,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if cond != IntCC::UnsignedLessThan
                || func.dfg.resolve_aliases(cargs[0]) != idx
                || !len_loads.contains(&func.dfg.resolve_aliases(cargs[1]))
            {
                continue;
            }
            let cmp = func.dfg.first_result(i);
            for &bb in body {
                let Some(t) = func.layout.last_inst(bb) else {
                    continue;
                };
                let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
                    continue;
                };
                if func.dfg.resolve_aliases(arg) != cmp {
                    continue;
                }
                let dests = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                if let Some(bc) = dests.first() {
                    let safe = bc.block(&func.dfg.value_lists);
                    if safe == store_b || dt.block_dominates(safe, store_b) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Every write in the loop must be either demonstrably outside the object
/// or one of the digit stores whose address merges the heap base with the
/// inline storage. A store with an object arm but no sibling heap arm is a
/// structural write and rejects the loop. Unknown merged roots reject too:
/// they may be a covert object provenance copy.
fn writes_confined(
    func: &Function,
    cfg: &ControlFlowGraph,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    cand: &Candidate,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    nocap: &FxHashMap<(Inst, u32), u64>,
) -> bool {
    let obj = cand.layout.obj;
    // One escape that can reach this loop is enough to make loaded memory a
    // possible provenance copy. The proof is not a profitability heuristic:
    // without it every arithmetic root is unknown.
    let prov = sheltered_obj_prov(func, cfg, pf, obj, h, nocap);
    for &b in body {
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_call() {
                if !cold_trap_call(func, i) {
                    tracing::debug!(target: "pliron::loopversion", "  reject call {i} in block{} op {:?}", b.as_u32(), op);
                    return false;
                }
                continue;
            }
            if op.can_store() && op != Opcode::Store {
                tracing::debug!(target: "pliron::loopversion", "  reject non-plain store {i} in block{} op {:?}", b.as_u32(), op);
                return false;
            }
            if op != Opcode::Store {
                continue;
            }
            let InstructionData::Store { args, offset, .. } = func.dfg.insts[i] else {
                continue;
            };
            let store_imm = i64::from(i32::from(offset));
            // The object pointer itself may not be stored anywhere: that
            // would give later memory a provenance copy this scan cannot see.
            if loadfwd::concrete(func, ps, args[0]).0 == Root::V(obj) {
                tracing::debug!(target: "pliron::loopversion", "  reject object-pointer store {i} in block{}", b.as_u32());
                return false;
            }
            let arms = loadfwd::addr_arms(func, ps, pf, &mut |_, _| None, args[1]);
            let mut has_obj = false;
            let mut has_heap = false;
            let mut bad = false;
            for &(r, lo, _) in &arms {
                let lo = lo.wrapping_add(store_imm);
                let Root::V(x) = r else {
                    continue;
                };
                if x == obj {
                    has_obj = true;
                    // The object side of a digit store is inline element
                    // storage, never a structural field. Dynamic index
                    // terms widen the high end; the constant low end is the
                    // inline base discovered from the representation diamond.
                    if lo != cand.layout.inline_off {
                        bad = true;
                    }
                } else if cand.heap_loads.contains(&func.dfg.resolve_aliases(x)) {
                    has_heap = true;
                } else if !clean_root(func, noalias, scoped_na, obj, &cand.heap_loads, prov.as_ref(), x) {
                    tracing::debug!(target: "pliron::loopversion", "  store {i} block{} unknown root {:?} arms {:?}", b.as_u32(), x, arms);
                    bad = true;
                }
            }
            if bad
                || (has_obj && !has_heap)
                || (has_heap && !len_guarded(func, ps, pf, dt, body, cand.layout, &cand.heap_loads, i, b))
            {
                tracing::debug!(target: "pliron::loopversion", "  reject store {i} block{} obj={has_obj} heap={has_heap} arms {:?}", b.as_u32(), arms);
                return false;
            }
        }
    }
    true
}

struct Repair {
    escaping: Vec<(Value, Vec<(Block, Inst)>)>,
    regions: Vec<(Block, FxHashSet<Block>)>,
}

/// The SSA repair feasibility half of `bcheck`'s loop-only unswitch. It is
/// separate so every fallible scan completes before the first IR mutation.
fn plan_repair(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
) -> Option<Repair> {
    // Exits must be plain branches (their targets may gain params).
    for &b in body {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let leaves = func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .any(|bc| !body.contains(&bc.block(&func.dfg.value_lists)));
        if leaves
            && !matches!(
                func.dfg.insts[t],
                InstructionData::Jump { .. } | InstructionData::Brif { .. } | InstructionData::BranchTable { .. }
            )
        {
            return None;
        }
    }
    let uses = crate::uses::Uses::new(func);
    let mut escaping: Vec<(Value, Vec<(Block, Inst)>)> = Vec::new();
    let mut nuses = 0usize;
    for &b in body {
        let defs: Vec<Value> = func
            .dfg
            .block_params(b)
            .iter()
            .copied()
            .chain(func.layout.block_insts(b).flat_map(|i| func.dfg.inst_results(i).to_vec()))
            .collect();
        for v in defs {
            let out: Vec<(Block, Inst)> =
                uses.sites(v).iter().copied().filter(|(u, _)| !body.contains(u)).collect();
            if !out.is_empty() {
                nuses += out.len();
                escaping.push((v, out));
            }
        }
    }
    if escaping.len() > MAX_ESCAPING || nuses > MAX_OUT_USES {
        return None;
    }
    let mut regions: Vec<(Block, FxHashSet<Block>)> = Vec::new();
    for (v, sites) in &escaping {
        let ty = func.dfg.value_type(*v);
        if !ty.is_int() || ty.bits() > 64 {
            return None;
        }
        let Some(dv) = def_block(func, *v) else {
            return None;
        };
        let mut between: FxHashSet<Block> = FxHashSet::default();
        let mut stack: Vec<Block> = sites.iter().map(|&(u, _)| u).collect();
        while let Some(b) = stack.pop() {
            if body.contains(&b) || !between.insert(b) {
                continue;
            }
            if between.len() > 512 {
                return None;
            }
            for p in cfg.pred_iter(b) {
                if !matches!(
                    func.dfg.insts[p.inst],
                    InstructionData::Jump { .. } | InstructionData::Brif { .. } | InstructionData::BranchTable { .. }
                ) {
                    return None;
                }
                if !body.contains(&p.block) && dt.block_dominates(dv, p.block) {
                    stack.push(p.block);
                }
            }
        }
        regions.push((dv, between));
    }
    Some(Repair { escaping, regions })
}

fn retarget_entries(func: &mut Function, entries: &[Edge], g: Block) {
    for e in entries {
        let args: Vec<BlockArg> = func.dfg.insts[e.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[e.slot]
            .args(&func.dfg.value_lists)
            .collect();
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[e.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot];
        *bc = BlockCall::new(g, args.iter().copied(), &mut dfg.value_lists);
    }
}

/// Clone `body`, leave the original loop unchanged, and repair values that
/// escape either version. This is `bcheck`'s loop-only unswitch SSA repair
/// with one deliberate semantic difference: the slow/original copy is not
/// folded. Folding it false is only legal when the version condition is
/// invariant unconditionally; here it is invariant only under the runtime
/// disjointness guard.
#[allow(clippy::too_many_arguments)]
fn execute_version(
    func: &mut Function,
    _cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    entries: &[Edge],
    _backs: &[Edge],
    repair: Repair,
    fold: &FxHashMap<Inst, usize>,
    fold_vals: &[Value],
    guard_cond: Value,
    seen: &mut FxHashSet<Block>,
) {
    let params = func.dfg.block_params(h).to_vec();
    let g = func.dfg.make_block();
    let pb = func.layout.inst_block(entries[0].inst).unwrap();
    func.layout.insert_block_after(g, pb);
    let gp: Vec<Value> = params
        .iter()
        .map(|&p| {
            let t = func.dfg.value_type(p);
            func.dfg.append_block_param(g, t)
        })
        .collect();
    let (bmap, vmap) = bcheck::clone_region_vm(func, h, body, fold);
    let orig_of: FxHashMap<Block, Block> = bmap.iter().map(|(&o, &c)| (c, o)).collect();
    retarget_entries(func, entries, g);
    let gpargs: Vec<BlockArg> = gp.iter().map(|&v| BlockArg::from(v)).collect();
    let hc = bmap[&h];
    seen.insert(hc);
    // Branch folding handles the control-flow diamonds immediately. Also
    // alias every cloned capacity comparison to true: downstream ifconv may
    // have turned, or may later turn, the same representation test into a
    // select. Under the fast-edge guard the comparison is invariantly true
    // either way, so both forms must fold to capture the prize.
    if let Some(&first) = fold_vals.iter().next() {
        let ty = func.dfg.value_type(first);
        let mut cpos = FuncCursor::new(func).at_first_insertion_point(hc);
        let one = cpos.ins().iconst(ty, 1);
        for &v in fold_vals {
            if let Some(&vc) = vmap.get(&v)
                && let Some(inst) = func.dfg.value_def(vc).inst()
                && func.dfg.inst_results(inst).len() == 1
            {
                func.dfg.clear_results(inst);
                func.layout.remove_inst(inst);
                func.dfg.change_to_alias(vc, one);
            }
        }
    }
    let mut pos = FuncCursor::new(func).at_bottom(g);
    pos.ins().brif(guard_cond, hc, &gpargs, h, &gpargs);

    // SSA repair, verbatim in spirit from bcheck's loop-only unswitch:
    // a block between the loop exits and an outside use reads the original
    // value from the original loop, the clone's value from the clone, and a
    // never-observed zero on edges outside the def's dominance region.
    let cfg2 = ControlFlowGraph::with_function(func);
    let entry = func.layout.entry_block().unwrap();
    let mut zeros: FxHashMap<Type, Value> = FxHashMap::default();
    for ((v, sites), (dv, between)) in repair.escaping.iter().zip(&repair.regions) {
        let (v, dv) = (*v, *dv);
        let vc = vmap.get(&v).copied().unwrap_or(v);
        let ty = func.dfg.value_type(v);
        let zero = *zeros.entry(ty).or_insert_with(|| {
            let mut pos = FuncCursor::new(func).at_first_insertion_point(entry);
            pos.ins().iconst(ty, 0)
        });
        let mut val: FxHashMap<Block, Value> = FxHashMap::default();
        let multi: Vec<Block> = between
            .iter()
            .copied()
            .filter(|&b| cfg2.pred_iter(b).count() > 1)
            .collect();
        for &b in &multi {
            let p = func.dfg.append_block_param(b, ty);
            val.insert(b, p);
        }
        let end = |val: &FxHashMap<Block, Value>, p: Block| -> Option<Value> {
            if body.contains(&p) {
                Some(if dt.block_dominates(dv, p) { v } else { zero })
            } else if let Some(&o) = orig_of.get(&p) {
                Some(if dt.block_dominates(dv, o) { vc } else { zero })
            } else if between.contains(&p) {
                val.get(&p).copied()
            } else {
                Some(zero)
            }
        };
        for _ in 0..between.len() + 1 {
            let mut progress = false;
            for &b in between {
                if val.contains_key(&b) {
                    continue;
                }
                if let Some(p) = cfg2.pred_iter(b).next()
                    && let Some(x) = end(&val, p.block)
                {
                    val.insert(b, x);
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        for &b in &multi {
            for p in cfg2.pred_iter(b) {
                let a = end(&val, p.block).unwrap_or(zero);
                let dfg = &mut func.dfg;
                for bc in dfg.insts[p.inst]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                {
                    if bc.block(&dfg.value_lists) == b {
                        bc.append_argument(a, &mut dfg.value_lists);
                    }
                }
            }
        }
        for &(u, i) in sites {
            let Some(&nv) = val.get(&u) else {
                continue;
            };
            let names: Vec<Value> =
                func.dfg.inst_values(i).filter(|&x| func.dfg.resolve_aliases(x) == v).collect();
            func.dfg.map_inst_values(i, |x| if names.contains(&x) { nv } else { x });
        }
    }
    bcheck::sweep_unreachable(func);
}

/// Emit the preheader field loads. They sit immediately before the single
/// entry edge's terminator — after reserve/realloc writes in the preheader,
/// never above them. Returns `(capacity, heap ptr, length)`.
fn emit_field_loads(func: &mut Function, entry: Edge, layout: Layout, ptr_ty: Type) -> (Value, Value, Value) {
    let fl = MemFlagsData::new().with_notrap();
    let mut pos = FuncCursor::new(func).at_inst(entry.inst);
    let cap = pos.ins().load(ptr_ty, fl, layout.obj, layout.cap_off as i32);
    let hp = pos.ins().load(ptr_ty, fl, layout.obj, layout.ptr_off as i32);
    let len = pos.ins().load(ptr_ty, fl, layout.obj, layout.len_off as i32);
    (cap, hp, len)
}

/// The once-per-loop guard: the capacity says heap-backed, and the heap
/// byte span is disjoint from the object byte span. All range arithmetic
/// is zero-extended to the double-width type, so pointer/length overflow
/// cannot wrap the comparison.
fn emit_guard(func: &mut Function, at: Inst, layout: Layout, cap: Value, hp: Value, len: Value, ptr_ty: Type) -> Option<Value> {
    let wide = match ptr_ty.bits() {
        32 => types::I64,
        64 => types::I128,
        _ => return None,
    };
    let mut pos = FuncCursor::new(func).at_inst(at);
    let k = pos.ins().iconst(ptr_ty, layout.inline_cap);
    let spilled = pos.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, cap, k);
    // `umax(len, cap)` is deliberate: cap is the allocation capacity and
    // len is the initialized prefix. Taking the max keeps the guard
    // conservative even for a malformed/in-transition pair.
    let count = pos.ins().umax(cap, len);
    let countw = pos.ins().uextend(wide, count);
    let elem = wide_iconst(&mut pos, wide, layout.elem_bytes as i64);
    let span = pos.ins().imul(countw, elem);
    let hpw = pos.ins().uextend(wide, hp);
    let hend = pos.ins().iadd(hpw, span);
    let objw = pos.ins().uextend(wide, layout.obj);
    let obytes = wide_iconst(&mut pos, wide, layout.obj_bytes as i64);
    let oend = pos.ins().iadd(objw, obytes);
    let before = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, hend, objw);
    let after = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, oend, hpw);
    let disjoint = pos.ins().bor(before, after);
    Some(pos.ins().band(spilled, disjoint))
}

#[allow(clippy::too_many_arguments)]
fn try_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    pf: &crate::proots::Facts,
    ps: &VMap<Value>,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    deref: &FxHashMap<Value, (u64, bool)>,
    target: &Target,
    name: &str,
    debug: bool,
    seen: &mut FxHashSet<Block>,
) -> usize {
    let h = la.loop_header(lp);
    macro_rules! bail {
        ($why:expr) => {{
            if debug {
                tracing::debug!(target: "pliron::loopversion", "loopversion {name} block{}: {}", h.as_u32(), $why);
            }
            return 0;
        }};
    }
    if !seen.insert(h) || !dt.is_reachable(h) {
        bail!("seen/unreachable");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    let n_insts: usize = body.iter().map(|&b| func.layout.block_insts(b).count()).sum();
    if n_insts > MAX_BODY_INSTS {
        bail!("too big ({n_insts})");
    }
    let edges = edges_to(func, cfg, h);
    let mut entries: Vec<Edge> = Vec::new();
    let mut backs: Vec<Edge> = Vec::new();
    for e in edges {
        let pb = func.layout.inst_block(e.inst).unwrap();
        if body.contains(&pb) {
            backs.push(e);
        } else {
            entries.push(e);
        }
    }
    if backs.is_empty() || entries.len() != 1 {
        bail!("not single-entry");
    }
    // The immediate-preheader subset: the entering edge is an unconditional
    // jump, so field loads inserted before it cannot execute on a path that
    // does not enter the loop, and they necessarily follow the preheader's
    // structural mutations.
    if func.dfg.insts[entries[0].inst].opcode() != Opcode::Jump {
        bail!("entry is not a jump");
    }

    let ptr_ty = crate::target::ptr_type(target);
    let entry_block = func.layout.entry_block().unwrap();
    let entry_params: FxHashSet<Value> = func.dfg.block_params(entry_block).iter().copied().collect();

    // Direct notrap object-field loads in this loop, keyed by their result.
    let mut field_loads: FxHashMap<Value, (Value, i64)> = FxHashMap::default();
    for &b in &body {
        for i in func.layout.block_insts(b) {
            if let Some((r, off, res)) = load_obj_field(func, ps, i) {
                field_loads.insert(func.dfg.resolve_aliases(res), (r, off));
            }
        }
    }

    // `icmp uge (load obj+C), K` feeding a brif in the loop. Group by
    // object+capacity offset; the mutable container has several such tests,
    // immutable-borrow containers have none left by this point.
    let mut groups: FxHashMap<(Value, i64, i64), Vec<CapTest>> = FxHashMap::default();
    for &b in &body {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if cond != IntCC::UnsignedGreaterThanOrEqual {
                continue;
            }
            let Some(k) = iconst(func, args[1]) else {
                continue;
            };
            let cmp = func.dfg.first_result(i);
            let la = func.dfg.resolve_aliases(args[0]);
            let Some((obj, cap_off)) = field_of_value(func, pf, &field_loads, la, 0) else {
                continue;
            };
            if !entry_params.contains(&obj)
                || !noalias.contains(&obj)
                || scoped_na.contains(&obj)
                || func.dfg.value_type(la) != ptr_ty
            {
                continue;
            }
            groups.entry((obj, cap_off, k)).or_default().push(CapTest { cmp, brif: i });
        }
    }
    // Keep only comparisons a body brif tests. Duplicated compares of the
    // same field each get their own fold entry.
    for &b in &body {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
            continue;
        };
        let arg = func.dfg.resolve_aliases(arg);
        for tests in groups.values_mut() {
            for test in tests.iter_mut() {
                if test.cmp == arg {
                    test.brif = t;
                }
            }
        }
    }

    let mut best: Option<((Value, i64, i64), Vec<CapTest>)> = None;
    for (key, tests) in groups {
        // The initializer put the compare inst in `brif`; overwrite proof
        // above is not representable as a separate field, so require the
        // terminator to be a Brif.
        let tests: Vec<CapTest> = tests
            .into_iter()
            .filter(|t| func.dfg.insts[t.brif].opcode() == Opcode::Brif)
            .collect();
        if tests.len() >= 2 && best.as_ref().is_none_or(|(_, b)| tests.len() > b.len()) {
            best = Some((key, tests));
        }
    }
    let Some(((obj, cap_off, k), tests)) = best else {
        bail!("no repeated spill-test brif");
    };
    let Some(&(obj_bytes, writable)) = deref.get(&obj) else {
        bail!("object has no deref extent");
    };
    if !writable || obj_bytes == 0 {
        bail!("object is not a writable nonzero-extent noalias param");
    }
    let Some(layout) = discover_layout(func, ps, pf, &field_loads, target, &tests, obj, cap_off, k, obj_bytes, deref) else {
        bail!("not the control-flow field-join shape");
    };

    // Every in-loop load of the heap-pointer field is a clean heap-base
    // leaf for the digit-store decomposition.
    let mut heap_loads = FxHashSet::default();
    for (&res, &(r, off)) in &field_loads {
        if r == obj && off == layout.ptr_off {
            heap_loads.insert(res);
        }
    }
    if heap_loads.is_empty() {
        bail!("no in-loop heap pointer field load");
    }
    // Every compare of this same capacity field is invariantly true in
    // the fast clone, whether it currently feeds a brif or a select (or
    // becomes one after ifconv). Keep the larger value set separate from
    // the repeated-brif profitability/layout set.
    let mut fold_vals = Vec::new();
    for &b in &body {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if cond != IntCC::UnsignedGreaterThanOrEqual || iconst(func, args[1]) != Some(k) {
                continue;
            }
            if field_of_value(func, pf, &field_loads, args[0], 0) == Some((obj, cap_off)) {
                fold_vals.push(func.dfg.first_result(i));
            }
        }
    }
    let cand = Candidate {
        layout,
        tests: tests.clone(),
        heap_loads,
    };
    if !writes_confined(func, cfg, ps, pf, dt, h, &body, &cand, noalias, scoped_na, nocap) {
        bail!("a write or call is outside the confined shape");
    }
    let Some(repair) = plan_repair(func, cfg, dt, &body) else {
        bail!("escaping SSA is not repairable");
    };

    // Everything fallible is behind us. Load the three fields in the
    // immediate preheader and build the guard there; clone the body, fold
    // recognized spill branches to their heap arm, and alias every same-field
    // capacity comparison true in the clone only (covers select uses too).
    let (cap, hp, len) = emit_field_loads(func, entries[0], layout, ptr_ty);
    let Some(guard) = emit_guard(func, entries[0].inst, layout, cap, hp, len, ptr_ty) else {
        bail!("unsupported pointer width");
    };
    let fold: FxHashMap<Inst, usize> = cand.tests.iter().map(|t| (t.brif, 0)).collect();
    execute_version(func, cfg, dt, h, &body, &entries, &backs, repair, &fold, &fold_vals, guard, seen);
    if debug {
        tracing::debug!(
            target: "pliron::loopversion",
            "loopversion {name}: block{} versioned ({} tests, cap+{}, {} body insts)",
            h.as_u32(),
            cand.tests.len(),
            layout.cap_off,
            n_insts
        );
    }
    1
}

/// Version loops whose per-iteration container representation tests the
/// guard makes invariant. One structural mutation per rescan, like bcheck:
/// cfg/dt/la are otherwise stale for the clone and the original.
#[allow(clippy::too_many_arguments)]
pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    deref: &FxHashMap<Value, (u64, bool)>,
    target: &Target,
    name: &str,
) -> usize {
    if !pliron_cfg::env_is("PLIRON_LOOPVERSION", "1") {
        return 0;
    }
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loopversion", tracing::Level::DEBUG);
    let mut n = 0;
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    for _ in 0..MAX_VERSIONS {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        let pf = crate::proots::facts_cfg(func, cfg);
        let ps = crate::proots::alias_of(&pf);
        let mut lps: Vec<Loop> = la.loops().collect();
        let depth = |lp: Loop| {
            let mut d = 0;
            let mut x = lp;
            while let Some(p) = la.loop_parent(x) {
                d += 1;
                x = p;
            }
            d
        };
        lps.sort_by_key(|&lp| depth(lp));
        let mut did = 0;
        for lp in lps.into_iter().take(MAX_LOOPS) {
            did = try_loop(
                func, cfg, dt, la, lp, &pf, &ps, noalias, scoped_na, nocap, deref, target, name, debug,
                &mut seen,
            );
            if did > 0 {
                an.invalidate(func);
                break;
            }
        }
        n += did;
        if did == 0 {
            break;
        }
    }
    n
}
