//! Bottom-up write-free inference (LLVM FunctionAttrs' `memory(read)`): a
//! body with no store, atomic, fence, inline asm, va_arg, memory-writing
//! intrinsic, or call to anything but a write-free function leaves memory as
//! it found it (stores into its own frame aside), so loadfwd keeps loads available across calls to it.

use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::operation::Operation;
use pliron::value::Value;
use pliron_llvm::ops::{
    AllocaOp, AtomicCmpxchgOp, AtomicLoadOp, AtomicRmwOp, AtomicStoreOp, CallIntrinsicOp, CallOp,
    FenceOp, GetElementPtrOp, InlineAsmOp, ReturnOp, StoreOp, UnreachableOp, VAArgOp,
};
use core::any::TypeId;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::inline::{blocks, direct_callee};
use crate::state::State;
use crate::{Syms, bodied};

/// libc functions that only read memory.
const LIBC: &[&str] = &["memcmp", "bcmp", "strlen"];

/// Intrinsic name prefixes that neither write memory nor synchronize.
pub(crate) const PURE: &[&str] = &[
    "llvm.ctlz.",
    "llvm.cttz.",
    "llvm.ctlz_nz",
    "llvm.cttz_nz",
    "llvm.ctpop.",
    "llvm.bswap.",
    "llvm.bitreverse.",
    "llvm.fshl.",
    "llvm.fshr.",
    "llvm.umin.",
    "llvm.umax.",
    "llvm.smin.",
    "llvm.smax.",
    "llvm.abs.",
    "llvm.assume",
    "llvm.expect.",
    "llvm.lifetime.",
    "llvm.uadd.",
    "llvm.sadd.",
    "llvm.usub.",
    "llvm.ssub.",
    "llvm.umul.",
    "llvm.smul.",
    "llvm.fabs.",
    "llvm.copysign.",
    "llvm.sqrt.",
    "llvm.fma.",
    "llvm.floor.",
    "llvm.ceil.",
    "llvm.trunc.",
    "llvm.round.",
];

/// An address into the function's own frame (an alloca through any GEP
/// chain; leaving the alloca is UB): stores there die with the frame.
pub(crate) fn frame_local(ctx: &Context, mut p: Value) -> bool {
    loop {
        match p.defining_op() {
            Some(d) if Operation::is_op::<AllocaOp>(d, ctx) => return true,
            Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => {
                p = d.deref(ctx).get_operand(ctx, 0)
            }
            _ => return false,
        }
    }
}

ascent::ascent! {
    /// Write effects as a least fixpoint (the complement of the optimistic
    /// "write-free until proven otherwise" table). Function ids index `Syms`.
    struct WriteFx;
    /// `f` has a write that isn't a call (store outside its frame, atomic,
    /// fence, asm, va_arg, memory-writing intrinsic) in a block that can
    /// still reach a normal return.
    relation ret_write(u32);
    /// The same but in a block that can't reach a return — unwind pads
    /// ending in `panic_cannot_unwind`, abort paths: the write is only
    /// seen by a path that never comes back.
    relation dead_write(u32);
    /// A direct call in `f` to `c`, whether it is an invoke, and whether a
    /// plain `unreachable` follows it (a panic: the write is only seen by
    /// unwinding).
    relation call(u32, u32, bool, bool);
    /// The same, restricted to calls in return-reaching blocks.
    relation callr(u32, u32, bool, bool);
    /// The same for an indirect call (callee unknown).
    relation icall(u32, bool, bool);
    /// The same, restricted to calls in return-reaching blocks.
    relation icallr(u32, bool, bool);
    /// Functions with a table entry: bodied ones and `LIBC`.
    relation known(u32);

    /// A call that may do anything.
    relation any(u32, bool, bool);
    any(f, inv, unr) <-- icall(f, inv, unr);
    any(f, inv, unr) <-- call(f, c, inv, unr), !known(c);

    /// May write at all.
    relation strict(u32);
    strict(f) <-- ret_write(f);
    strict(f) <-- dead_write(f);
    strict(f) <-- any(f, _, _);
    strict(f) <-- call(f, c, _, _), strict(c);

    /// May write on a path that returns normally. An invoke may land in
    /// `f`'s own pad and return, so it needs a strictly write-free callee.
    /// Calls and writes in dead blocks can't be observed by a return.
    relation on_return(u32);
    on_return(f) <-- ret_write(f);
    on_return(f) <-- icallr(f, inv, unr), if *inv || !*unr;
    on_return(f) <-- callr(f, c, inv, unr), !known(c), if *inv || !*unr;
    on_return(f) <-- callr(f, c, true, _), strict(c);
    on_return(f) <-- callr(f, c, false, false), on_return(c);
}

/// Flat reverse-BFS equivalent of `WriteFx` (`PLIRON_NOWRITE_FAST=1`).
#[derive(Default)]
struct WriteFxFast {
    known: Vec<bool>,
    ret_write: Vec<bool>,
    dead_write: Vec<bool>,
    icall: Vec<bool>,
    icallr_ret: Vec<bool>,
    /// Direct calls `(f, c, inv, unr, cr)`.
    calls: Vec<(u32, u32, bool, bool, bool)>,
}

impl WriteFxFast {
    fn grow(&mut self, id: u32) {
        let need = id as usize + 1;
        if self.known.len() < need {
            self.known.resize(need, false);
            self.ret_write.resize(need, false);
            self.dead_write.resize(need, false);
            self.icall.resize(need, false);
            self.icallr_ret.resize(need, false);
        }
    }

    fn solve(&self) -> (Vec<bool>, Vec<bool>) {
        let n = self.known.len();
        let mut strict = vec![false; n];
        let mut on_return = vec![false; n];
        let mut rcall: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut rcallr_plain: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut wl = Vec::new();
        for f in 0..n {
            if self.ret_write[f] || self.dead_write[f] || self.icall[f] {
                strict[f] = true;
                wl.push(f as u32);
            }
        }
        for &(f, c, inv, unr, cr) in &self.calls {
            let ku = self.known[c as usize];
            if !ku {
                if !strict[f as usize] {
                    strict[f as usize] = true;
                    wl.push(f);
                }
                if cr && (inv || !unr) {
                    on_return[f as usize] = true;
                }
            } else {
                rcall[c as usize].push(f);
                if cr && !inv && !unr {
                    rcallr_plain[c as usize].push(f);
                }
            }
        }
        while let Some(c) = wl.pop() {
            for &f in &rcall[c as usize] {
                if !strict[f as usize] {
                    strict[f as usize] = true;
                    wl.push(f);
                }
            }
        }
        for f in 0..n {
            if self.ret_write[f] || self.icallr_ret[f] {
                on_return[f] = true;
            }
        }
        for &(f, c, inv, _, cr) in &self.calls {
            if cr && inv && self.known[c as usize] && strict[c as usize] {
                on_return[f as usize] = true;
            }
        }
        for f in 0..n {
            if on_return[f] {
                wl.push(f as u32);
            }
        }
        while let Some(c) = wl.pop() {
            for &f in &rcallr_plain[c as usize] {
                if !on_return[f as usize] {
                    on_return[f as usize] = true;
                    wl.push(f);
                }
            }
        }
        (strict, on_return)
    }
}

// r[impl iropt.ipo.nowrite]
pub fn run(ctx: &Context, st: &mut State) {
    let bodied = bodied(ctx, st);
    let fast = crate::env_is("PLIRON_NOWRITE_FAST", "1");
    let mut ids = Syms::default();
    let mut p = WriteFx::default();
    let mut pf = WriteFxFast::default();
    for s in LIBC
        .iter()
        .copied()
        .chain(bodied.iter().map(|s| s.as_str()))
    {
        let id = ids.id(s);
        if fast {
            pf.grow(id);
            pf.known[id as usize] = true;
        } else {
            p.known.push((id,));
        }
    }
    for s in &bodied {
        let f = ids.id(s);
        if fast {
            pf.grow(f);
        }
        let bs = blocks(ctx, st.funcs[s].op);
        // Blocks that can still reach a normal return: backward reach from
        // `return`/`become` blocks over CFG+invoke edges. Pads that only
        // reach `panic_cannot_unwind` or `unreachable` stay out — writes
        // there (e.g. `pliron.eh.exn` clearing the flag) die with the path.
        // Indexed by position in `bs`: every block the walk can enter is
        // one of them (it starts at `bs` blocks and steps to predecessors,
        // which are `bs` blocks), so an edge into a block outside `bs` is
        // never walked back from.
        let bidx: FxHashMap<Ptr<BasicBlock>, u32> =
            bs.iter().enumerate().map(|(i, &b)| (b, i as u32)).collect();
        let mut can_ret = vec![false; bs.len()];
        let mut wl: Vec<u32> = Vec::new();
        let mut rp: Vec<Vec<u32>> = vec![Vec::new(); bs.len()];
        let ret_tid = TypeId::of::<ReturnOp>();
        for (bi, &b) in bs.iter().enumerate() {
            let bi = bi as u32;
            // `false`: no op of `b` is an invoke (skips a probe per op).
            let may_inv = st.invokes.may_be_in(ctx, b);
            for op in b.deref(ctx).iter(ctx) {
                for s in op.deref(ctx).successors(ctx) {
                    if let Some(&si) = bidx.get(&s) {
                        rp[si as usize].push(bi);
                    }
                }
                if may_inv
                    && let Some(&(l, _)) = st.invokes.get(op)
                    && let Some(&li) = bidx.get(&l)
                {
                    rp[li as usize].push(bi);
                }
                if (Operation::op_type_id(op, ctx) == ret_tid
                    || st.calls.get(op).is_some_and(|ci| ci.tail))
                    && !can_ret[bi as usize]
                {
                    can_ret[bi as usize] = true;
                    wl.push(bi);
                }
            }
        }
        while let Some(b) = wl.pop() {
            for &p in &rp[b as usize] {
                if !can_ret[p as usize] {
                    can_ret[p as usize] = true;
                    wl.push(p);
                }
            }
        }
        let mut os = Vec::new();
        for (bi, b) in bs.into_iter().enumerate() {
            let cr = can_ret[bi];
            crate::inline::ops_into(ctx, b, &mut os);
            for (k, &op) in os.iter().enumerate() {
                // One `TypeId` read per op for the tests below (each
                // `is_op` re-reads the op's kind tables).
                let tid = Operation::op_type_id(op, ctx);
                macro_rules! is {
                    ($t:ty) => {
                        tid == TypeId::of::<$t>()
                    };
                }
                if is!(CallOp) {
                    let inv = st.invokes.contains(op);
                    // A tail call *is* the caller's exit: `unreachable` after
                    // it can't hide writes from a normal return (matches
                    // `can_ret` above and `willreturn.rs`).
                    let tail = st.calls.get(op).is_some_and(|ci| ci.tail);
                    let unr = !tail
                        && os
                            .get(k + 1)
                            .is_some_and(|&n| Operation::is_op::<UnreachableOp>(n, ctx));
                    match direct_callee(ctx, st, op) {
                        Some(c) => {
                            let cid = ids.id(c);
                            if fast {
                                pf.grow(cid);
                                pf.calls.push((f, cid, inv, unr, cr));
                            } else {
                                p.call.push((f, cid, inv, unr));
                                if cr {
                                    p.callr.push((f, cid, inv, unr));
                                }
                            }
                        }
                        None => {
                            if fast {
                                pf.icall[f as usize] = true;
                                if cr && (inv || !unr) {
                                    pf.icallr_ret[f as usize] = true;
                                }
                            } else {
                                p.icall.push((f, inv, unr));
                                if cr {
                                    p.icallr.push((f, inv, unr));
                                }
                            }
                        }
                    }
                } else if (is!(StoreOp) && !frame_local(ctx, op.deref(ctx).get_operand(ctx, 1)))
                    || is!(AtomicRmwOp)
                    || is!(AtomicCmpxchgOp)
                    || is!(FenceOp)
                    || is!(AtomicLoadOp)
                    || is!(AtomicStoreOp)
                    || is!(InlineAsmOp)
                    || is!(VAArgOp)
                    || (is!(CallIntrinsicOp)
                        && !st
                            .intrinsics.get(op)
                            .is_some_and(|n| PURE.iter().any(|p| n.starts_with(p))))
                {
                    if fast {
                        if cr {
                            pf.ret_write[f as usize] = true;
                        } else {
                            pf.dead_write[f as usize] = true;
                        }
                    } else if cr {
                        p.ret_write.push((f,));
                    } else {
                        p.dead_write.push((f,));
                    }
                }
            }
        }
    }
    let nw: FxHashMap<String, bool> = if fast {
        let (strict, on_return) = pf.solve();
        LIBC.iter()
            .map(|s| (s.to_string(), true))
            .chain(bodied.iter().filter_map(|s| {
                let f = ids.id(s) as usize;
                (!on_return[f]).then(|| (s.clone(), !strict[f]))
            }))
            .collect()
    } else {
        p.run();
        let strict: FxHashSet<u32> = p.strict.iter().map(|&(f,)| f).collect();
        let on_return: FxHashSet<u32> = p.on_return.iter().map(|&(f,)| f).collect();
        // true: never writes; false: writes only on paths that end in a plain
        // noreturn call (a panic), so a normal return saw no write.
        LIBC.iter()
            .map(|s| (s.to_string(), true))
            .chain(bodied.iter().filter_map(|s| {
                let f = ids.id(s);
                (!on_return.contains(&f)).then(|| (s.clone(), !strict.contains(&f)))
            }))
            .collect()
    };
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        let strict = nw.values().filter(|&&v| v).count() - LIBC.len();
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "nowrite {}: {} of {} bodies write-free, {} more on return",
                st.cgu,
                strict,
                bodied.len(),
                nw.len() - LIBC.len() - strict
            )
        };
    }
    for s in &bodied {
        crate::dump_fact("nowrite", s, &nw.get(s));
    }
    st.nowrite = nw.into_iter().collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_matches_ascent_writefx() {
        let mut p = WriteFx::default();
        let mut pf = WriteFxFast::default();
        let n = 8u32;
        pf.grow(n);
        for f in [0u32, 1, 2, 3, 4, 5, 6] {
            p.known.push((f,));
            pf.known[f as usize] = true;
        }
        // 0: pure leaf; 1: dead_write only; 2: ret_write; 3: invokes 1;
        // 4: plain call to 1 followed by unreachable; 5: plain call to unknown (unr=true);
        // 6: calls 0 & 4; 7: unknown external.
        p.dead_write.push((1,));
        pf.dead_write[1] = true;
        p.ret_write.push((2,));
        pf.ret_write[2] = true;
        for (f, c, inv, unr, cr) in [
            (3, 1, true, false, true),
            (4, 1, false, true, true),
            (5, 7, false, true, true),
            (6, 0, false, false, true),
            (6, 4, false, false, true),
            (0, 2, false, false, false), // dead-block call to ret_write
        ] {
            p.call.push((f, c, inv, unr));
            if cr {
                p.callr.push((f, c, inv, unr));
            }
            pf.calls.push((f, c, inv, unr, cr));
        }
        p.run();
        let (fs, fr) = pf.solve();
        let s: FxHashSet<u32> = p.strict.iter().map(|&(f,)| f).collect();
        let r: FxHashSet<u32> = p.on_return.iter().map(|&(f,)| f).collect();
        for f in 0..n {
            assert_eq!(fs[f as usize], s.contains(&f), "strict mismatch on {f}");
            assert_eq!(fr[f as usize], r.contains(&f), "on_return mismatch on {f}");
        }
    }

    #[test]
    fn r10_tail_call_before_unreachable_still_writes_on_return() {
        use crate::state::{CallInfo, FuncInfo};
        use pliron::builtin::op_interfaces::CallOpCallable;
        use pliron::op::Op;
        use pliron_llvm::ops::FuncOp;

        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @caller: llvm.func <llvm.void() variadic = false> [] {
          ^e():
            llvm.unreachable
          }
        }"#;
        let mut ctx = Context::new();
        let mod_op = pliron::parsable::parse_from_str(
            pliron::irfmt::parsers::spaced(pliron::operation::Operation::top_level_parser()),
            &mut ctx,
            input,
        )
        .expect("parse fixture");
        let fop = blocks(&ctx, mod_op)
            .into_iter()
            .flat_map(|b| crate::inline::ops(&ctx, b))
            .next()
            .expect("func op");
        let fty = Operation::get_op::<FuncOp>(fop, &ctx).unwrap().get_type(&ctx);
        let entry = blocks(&ctx, fop)[0];
        let unr = crate::inline::ops(&ctx, entry)[0];
        let call = CallOp::new(
            &mut ctx,
            CallOpCallable::Direct(pliron::identifier::Identifier::try_from("ext_writer").unwrap()),
            fty,
            vec![],
        );
        let cop = call.get_operation();
        cop.insert_before(&ctx, unr);

        let mut st = State::default();
        st.funcs.insert(
            "caller".into(),
            FuncInfo {
                op: fop,
                ty: fty.into(),
                linkage: pliron_ir_opt_linkage(),
                exts: Default::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: false,
                odr: false,
                sret_ty: None,
                frozen: vec![],
                noalias: vec![],
                nonnull: vec![],
                ret_nonnull: 0,
                nparams: 0,
                tail_cc: false,
                target_features: 0,
            },
        );
        st.calls.insert(
            cop,
            CallInfo {
                fn_ty: fty.into(),
                exts: Default::default(),
                foreign: false,
                cc: None,
                tail: true,
                nocap: None,
                sret_nocap: false,
                arg_extent: None,
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: Some("ext_writer".into()),
                noret: false,
            },
        );
        run(&ctx, &mut st);
        assert!(
            !st.nowrite.contains_key("caller"),
            "tail call to unknown writer followed by unreachable must not be marked nowrite=false"
        );
    }

    fn pliron_ir_opt_linkage() -> cranelift_module::Linkage {
        cranelift_module::Linkage::Local
    }
}
