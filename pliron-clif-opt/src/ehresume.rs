//! Inlined `resume` as a branch (`PLIRON_EHRESUME=1`, opt-in; native).
//!
//! A callee's `resume` lowers to `call _Unwind_Resume(exn)`. Inlined at an
//! invoke, the inliner makes every call of the clone an invoke of the
//! site's landing pad, that one too:
//! `try_call _Unwind_Resume(e), normal, [ cleanup: pad(exn0) ]`. The
//! unwinder then leaves the frame's cleanup by raising again, the
//! personality finds this very call site and lands in `pad` with
//! `exn0 = e`. A jump does the same: `jump pad(e)`. LLVM's inliner turns
//! an inlined `resume` into a branch to the site's unwind destination for
//! the same reason.
//!
//! What it buys: each such invoke was a call plus a cold `trap` block, and
//! the cleanup chains ahead of it could not merge (num-bigint's `mac3` had
//! 21 `_Unwind_Resume` calls, LLVM's one).
//!
//! Only a cleanup handler (`EXCEPTION_HANDLER_CLEANUP`, tag 0), the only
//! item of the table, whose block call passes the exception pointer as
//! `TryCallExn(0)`: a catch handler is entered by the personality's
//! choice, and that choice is left to the unwinder.

use cranelift_codegen::ir::{
    BlockArg, ExceptionTableItem, ExternalName, FuncRef, Function, InstBuilder, InstructionData, Opcode,
};
use rustc_hash::FxHashSet;

/// The cleanup tag `pliron-clif-lower` gives an invoke's landing pad.
const CLEANUP_TAG: u32 = 0;

/// `_Unwind_Resume` by the module's symbol table.
fn resume_refs(f: &Function, fn_names: &[String]) -> FxHashSet<FuncRef> {
    f.dfg
        .ext_funcs
        .keys()
        .filter(|&fr| match f.dfg.ext_funcs[fr].name {
            ExternalName::User(u) => {
                let un = &f.params.user_named_funcs()[u];
                un.namespace == 0
                    && fn_names.get(un.index as usize).is_some_and(|s| s == "_Unwind_Resume")
            }
            _ => false,
        })
        .collect()
}

pub fn run(func: &mut Function, fn_names: &[String]) -> usize {
    let refs = resume_refs(func, fn_names);
    if refs.is_empty() {
        return 0;
    }
    let mut todo = Vec::new();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::TryCall { opcode: Opcode::TryCall, func_ref, args, exception } = func.dfg.insts[t]
        else {
            continue;
        };
        if !refs.contains(&func_ref) {
            continue;
        }
        let cargs = args.as_slice(&func.dfg.value_lists);
        if cargs.len() != 1 {
            continue;
        }
        let e = cargs[0];
        let items: Vec<ExceptionTableItem> = func.dfg.exception_tables[exception].items().collect();
        let [ExceptionTableItem::Tag(tag, bc)] = items[..] else { continue };
        if tag.as_u32() != CLEANUP_TAG {
            continue;
        }
        let pad = bc.block(&func.dfg.value_lists);
        let params = func.dfg.block_params(pad);
        let mut jargs = Vec::new();
        let mut ok = true;
        for (k, a) in bc.args(&func.dfg.value_lists).enumerate() {
            match a {
                BlockArg::Value(v) => jargs.push(BlockArg::Value(v)),
                BlockArg::TryCallExn(0)
                    if params.get(k).is_some_and(|&p| func.dfg.value_type(p) == func.dfg.value_type(e)) =>
                {
                    jargs.push(BlockArg::Value(e))
                }
                _ => ok = false,
            }
        }
        if ok {
            todo.push((t, pad, jargs));
        }
    }
    let n = todo.len();
    for (t, pad, jargs) in todo {
        func.replace(t).jump(pad, &jargs);
    }
    n
}
