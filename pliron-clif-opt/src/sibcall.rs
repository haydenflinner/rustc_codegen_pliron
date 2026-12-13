//! Sibling calls on the platform ABI (aarch64, x86-64 SystemV and Win64
//! fastcall; default on since
//! 2026-11-19, `PLIRON_SIBCALL=0` off).
//!
//! Shape: a call whose results are returned as they are:
//!
//! ```text
//! v2, v3 = call fn7(v0, v1)
//! return v2, v3
//! ```
//!
//! LLVM emits the frame's restores and a `b fn7` for it; we emitted the
//! restores around a `bl fn7` and a `ret`, so a state machine whose states
//! are functions (lol_html's `data_state` → `tag_open_state` → ...) paid a
//! frame, a link-register save and a return per transition. Evidence:
//! html-rewriter's aarch64 binary has 955 `b <function>` in LLVM's code
//! and 278 in ours, with 519 `bl; restores; ret` tails left.
//!
//! Rule: the call becomes `return_call` when
//! * the caller and the callee use the same calling convention: the
//!   `tail` one of the internal functions (which `pliron-clif-lower`
//!   never tail-called unless the source said `become`), or a platform
//!   one (the vendored Cranelift allows `return_call` from `SystemV` and
//!   `AppleAarch64` unless `PLIRON_SIBCALL=0`),
//! * neither signature has a stack argument or a stack return area
//!   (checked by [`reg_only`], conservatively: there is no frame to
//!   rewrite and the caller pops nothing),
//! * the signatures return the same types in the same registers, and the
//!   `return` takes the call's results in order,
//! * no stack slot of this function can be seen by the callee: every use
//!   of a slot address (and of the `iadd`s / `uextend`s derived from it)
//!   is the address of a load or a store, a compare, or a `nocap` operand
//!   of a call (so a slot address in a stored value, a branch argument,
//!   an unproven call operand or the callee's own operands keeps the
//!   frame).
//!
//! An indirect call is a candidate on the `tail` convention (whose
//! `return_call_indirect` pins its target register to `x1`) and, since
//! 2026-11-24 (`PLIRON_SIBCALL_IND=0` off), on the platform conventions,
//! where the vendored emitter pins the target to `x17` — never an
//! argument register, and untouched by the tail-call restore sequence.
//!
//! A `try_call` is not a candidate (the landing pad needs the frame), and
//! neither is a call followed by anything but the `return`.
//! `fastcc` records nothing for a function with a tail call, so callers
//! assume the platform's full clobber set across it.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{
    ArgumentPurpose, Block, Function, Inst, InstBuilder, InstructionData, Opcode, Signature, Value,
};
use cranelift_codegen::isa::CallConv;
use pliron_cfg::target::Target;
use rustc_hash::{FxHashMap, FxHashSet};

/// Whether both argument and return values of `sig` fit in registers.
/// This is a conservative model of the ABIs Cranelift implements. x64
/// SystemV has six integer argument registers (against aarch64's eight)
/// and, with the LLVM ABI extensions the backend always sets, three
/// integer return registers; an `i128` argument occupies a register pair
/// there. The `tail` convention keeps the historical six-integer-argument
/// cap. Vector values wider than one xmm/vector register are rejected.
pub fn reg_only(sig: &Signature, target: Target) -> bool {
    let x64 = target.is_x64();
    if x64 && sig.call_conv == CallConv::WindowsFastcall {
        // Win64 fastcall assigns argument lanes by absolute position:
        // the integer lanes rcx/rdx/r8/r9 and the float lanes xmm0-3
        // share positions, so position 2 is r8 for an integer and xmm2
        // for a float. Every scalar parameter therefore occupies exactly
        // one of the four positions regardless of class. 128-bit vectors
        // are passed indirectly (a pointer to caller memory, which dies
        // with the frame) and the lane pairing of `i128` depends on the
        // positions around it, so both are rejected outright. Returns go
        // to rax/xmm0; multi-value returns are left to the `tail`
        // convention until the LLVM-extension lanes are proven here.
        let scalar = |p: &cranelift_codegen::ir::AbiParam| {
            let t = p.value_type;
            (t.is_int() && t.bits() <= 64 && p.purpose == ArgumentPurpose::Normal)
                || t.is_float()
        };
        let sret = sig
            .params
            .iter()
            .any(|p| p.purpose == ArgumentPurpose::StructReturn);
        if sret {
            return false;
        }
        let ok_args = sig.params.iter().all(scalar) && sig.params.len() <= 4;
        let ok_rets = sig.returns.len() <= 1 && sig.returns.iter().all(scalar);
        return ok_args && ok_rets;
    }
    let fits = |params: &[cranelift_codegen::ir::AbiParam], rets: bool| -> bool {
        let (max_ints, max_vecs) = if x64 {
            if rets && sig.call_conv != CallConv::Tail {
                // rax/rdx/rcx with `enable_llvm_abi_extensions` (the
                // backend sets it); xmm0/xmm1 for floats and vectors.
                (3, 2)
            } else if rets {
                // x64 `tail` returns integers in rax/rcx/rdx/rsi/rdi/r8/r9/r10;
                // floats are capped as above for Windows safety.
                (8, 6)
            } else if sig.call_conv == CallConv::Tail {
                // x64 `tail` integer arguments use the six SysV lanes.
                // Keep floats at the Windows fastcall-lane count too:
                // `Target` does not carry the operating system, and xmm6/7
                // are argument registers only off Windows.
                (6, 6)
            } else {
                // SystemV arguments: rdi/rsi/rdx/rcx/r8/r9 and xmm0-7.
                (6, 8)
            }
        } else if sig.call_conv == CallConv::Tail {
            (6, 8)
        } else {
            (8, 8)
        };
        let (mut ints, mut vecs) = (0u32, 0u32);
        for p in params {
            match p.purpose {
                ArgumentPurpose::Normal => {}
                // x8 on aarch64 is outside the ordinary argument registers.
                // x64 uses the first integer argument register for the
                // return-area pointer, so count it there.
                ArgumentPurpose::StructReturn => {
                    if x64 && !rets {
                        ints += 1;
                    }
                    continue;
                }
                _ => return false,
            }
            let t = p.value_type;
            if t == types::I128 {
                // aarch64 may skip a register for the 16-byte alignment;
                // x64 SystemV uses a consecutive pair (or goes wholly to
                // the stack, which this conservative count rejects).
                ints += if x64 { 2 } else { 3 };
            } else if t.is_int() {
                ints += 1;
            } else if t.is_float() || t.is_vector() {
                if t.bits() > 128 {
                    return false;
                }
                vecs += 1;
            } else {
                return false;
            }
        }
        ints <= max_ints && vecs <= max_vecs
    };
    fits(&sig.params, false) && fits(&sig.returns, true)
}

/// A call directly followed by a `return` of its results.
struct Site {
    call: Inst,
    ret: Inst,
}

/// Turns eligible `call; return` tails into `return_call`. `nocap` is the
/// pipeline's `(call, operand) -> bytes` fact table. Returns the number
/// of calls turned. Linear in the function.
pub fn run(func: &mut Function, nocap: &FxHashMap<(Inst, u32), u64>, target: Target) -> usize {
    let cc = func.signature.call_conv;
    if !matches!(
        cc,
        CallConv::SystemV | CallConv::AppleAarch64 | CallConv::Tail | CallConv::WindowsFastcall
    ) || !reg_only(&func.signature, target)
        || !func.dynamic_stack_slots.is_empty()
    {
        return 0;
    }
    let mut sites: Vec<Site> = Vec::new();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for &b in &blocks {
        let Some(ret) = func.layout.last_inst(b) else {
            continue;
        };
        if func.dfg.insts[ret].opcode() != Opcode::Return {
            continue;
        }
        let Some(call) = func.layout.prev_inst(ret) else {
            continue;
        };
        let sig_ref = match func.dfg.insts[call] {
            InstructionData::Call {
                opcode: Opcode::Call,
                func_ref,
                ..
            } => func.dfg.ext_funcs[func_ref].signature,
            // The aarch64 `return_call_indirect` pins its target to `x1`
            // under the `tail` convention (whose arguments skip `x0`/`x1`)
            // and to `x17` — never an argument register — on the platform
            // conventions (`PLIRON_SIBCALL_IND`, default on).
            InstructionData::CallIndirect {
                opcode: Opcode::CallIndirect,
                sig_ref,
                ..
            } if cc == CallConv::Tail || pliron_cfg::env_is("PLIRON_SIBCALL_IND", "1") => sig_ref,
            _ => continue,
        };
        let callee = &func.dfg.signatures[sig_ref];
        if callee.call_conv != cc
            || !reg_only(callee, target)
            || callee.returns != func.signature.returns
        {
            continue;
        }
        let results = func.dfg.inst_results(call);
        let rets = func.dfg.inst_args(ret);
        if results.len() != rets.len()
            || !results
                .iter()
                .zip(rets)
                .all(|(&r, &v)| r == func.dfg.resolve_aliases(v))
        {
            continue;
        }
        sites.push(Site { call, ret });
    }
    if sites.is_empty() {
        return 0;
    }
    let (escaped, tainted) = slot_reach(func, nocap);
    if escaped {
        return 0;
    }
    let mut done = 0;
    for s in sites {
        // The callee's operands must not point into this frame.
        if func
            .dfg
            .inst_args(s.call)
            .iter()
            .any(|&a| tainted.contains(&func.dfg.resolve_aliases(a)))
            || !pliron_cfg::bisect("sibcall")
        {
            continue;
        }
        let args: Vec<Value> = func
            .dfg
            .inst_args(s.call)
            .iter()
            .map(|&v| func.dfg.resolve_aliases(v))
            .collect();
        let data = func.dfg.insts[s.call].clone();
        let loc = func.srcloc(s.call);
        let mut cur = FuncCursor::new(func).at_inst(s.ret);
        let new = match data {
            InstructionData::Call { func_ref, .. } => cur.ins().return_call(func_ref, &args),
            InstructionData::CallIndirect { sig_ref, .. } => {
                cur.ins().return_call_indirect(sig_ref, args[0], &args[1..])
            }
            _ => unreachable!(),
        };
        func.set_srcloc(new, loc);
        func.layout.remove_inst(s.call);
        func.layout.remove_inst(s.ret);
        done += 1;
    }
    done
}

/// Whether any stack slot address of the function escapes (is seen by
/// anything but loads, stores through it, compares and `nocap` call
/// operands), and the set of values derived from slot addresses.
fn slot_reach(func: &Function, nocap: &FxHashMap<(Inst, u32), u64>) -> (bool, FxHashSet<Value>) {
    let mut tainted: FxHashSet<Value> = FxHashSet::default();
    if !func.sized_stack_slots.values().any(|d| d.size > 0) {
        return (false, tainted);
    }
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(func.dfg.insts[i], InstructionData::StackAddr { .. }) {
                tainted.insert(func.dfg.first_result(i));
            }
        }
    }
    if tainted.is_empty() {
        return (false, tainted);
    }
    // Derived values: address arithmetic. Layout order is not dominance
    // order, so repeat until nothing is added (a few rounds at most).
    let mut rounds = 0;
    loop {
        let mut grew = false;
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                if !propagates(func.dfg.insts[i].opcode()) {
                    continue;
                }
                let any = func
                    .dfg
                    .inst_args(i)
                    .iter()
                    .any(|&a| tainted.contains(&func.dfg.resolve_aliases(a)));
                if any && tainted.insert(func.dfg.first_result(i)) {
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
        rounds += 1;
        if rounds > 8 {
            return (true, tainted);
        }
    }
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op == Opcode::StackAddr || propagates(op) {
                continue;
            }
            let args = func.dfg.inst_args(i);
            let hit = |v: Value| tainted.contains(&func.dfg.resolve_aliases(v));
            // Branch arguments are not in `inst_args`; `inst_values` has them.
            if !func.dfg.inst_values(i).any(hit) {
                continue;
            }
            let ok = match op {
                // Address operand only (arg 0 of a load, arg 1 of a store).
                Opcode::Load
                | Opcode::Uload8
                | Opcode::Sload8
                | Opcode::Uload16
                | Opcode::Sload16
                | Opcode::Uload32
                | Opcode::Sload32 => true,
                Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32 => {
                    !hit(args[0])
                }
                Opcode::Icmp => true,
                Opcode::Call => args
                    .iter()
                    .enumerate()
                    .all(|(k, &a)| !hit(a) || nocap.contains_key(&(i, k as u32))),
                _ => false,
            };
            if !ok {
                return (true, tainted);
            }
        }
    }
    (false, tainted)
}

/// Opcodes whose result is an address derived from an operand.
fn propagates(op: Opcode) -> bool {
    matches!(op, Opcode::Iadd | Opcode::Isub | Opcode::Uextend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::types::I64;
    use cranelift_codegen::ir::{
        AbiParam, MemFlagsData, StackSlotData, StackSlotKind, UserFuncName,
    };

    fn sig(cc: CallConv) -> Signature {
        let mut s = Signature::new(cc);
        s.params.push(AbiParam::new(I64));
        s.returns.push(AbiParam::new(I64));
        s
    }

    /// `f(x) { return g(x) }`, with a slot address optionally handed to
    /// `g` or stored somewhere first.
    fn build(cc: CallConv, slot_arg: bool) -> (Function, Block) {
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig(cc));
        let ss =
            func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let sr = func.import_signature(sig(cc));
        let uref =
            func.declare_imported_user_function(cranelift_codegen::ir::UserExternalName::new(0, 1));
        let g = func.import_function(cranelift_codegen::ir::ExtFuncData {
            name: cranelift_codegen::ir::ExternalName::user(uref),
            signature: sr,
            colocated: true,
            patchable: false,
        });
        let b = func.dfg.make_block();
        func.layout.append_block(b);
        let x = func.dfg.append_block_param(b, I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(b);
        let a = cur.ins().stack_addr(I64, ss, 0);
        cur.ins().store(MemFlagsData::new().with_notrap(), x, a, 0);
        let arg = if slot_arg { a } else { x };
        let call = cur.ins().call(g, &[arg]);
        let r = cur.func.dfg.first_result(call);
        cur.ins().return_(&[r]);
        (func, b)
    }

    fn count(func: &Function, b: Block, op: Opcode) -> usize {
        func.layout
            .block_insts(b)
            .filter(|&i| func.dfg.insts[i].opcode() == op)
            .count()
    }

    #[test]
    fn call_before_return_becomes_return_call() {
        let (mut func, b) = build(CallConv::SystemV, false);
        assert_eq!(run(&mut func, &Default::default(), Target::aarch64()), 1);
        assert_eq!(count(&func, b, Opcode::ReturnCall), 1);
        assert_eq!(count(&func, b, Opcode::Call), 0);
        assert_eq!(count(&func, b, Opcode::Return), 0);
    }

    /// The callee must not be handed a pointer into the dying frame.
    #[test]
    fn slot_address_argument_keeps_the_call() {
        let (mut func, b) = build(CallConv::SystemV, true);
        assert_eq!(run(&mut func, &Default::default(), Target::aarch64()), 0);
        assert_eq!(count(&func, b, Opcode::Call), 1);
        assert_eq!(count(&func, b, Opcode::Return), 1);
    }

    /// Internal functions (the `tail` convention) are tail-called too.
    #[test]
    fn tail_convention_converts() {
        let (mut func, b) = build(CallConv::Tail, false);
        assert_eq!(run(&mut func, &Default::default(), Target::aarch64()), 1);
        assert_eq!(count(&func, b, Opcode::ReturnCall), 1);
    }

    /// A callee on another convention is not a candidate.
    #[test]
    fn mixed_conventions_keep_the_call() {
        let (mut func, b) = build(CallConv::SystemV, false);
        let sr = func.import_signature(sig(CallConv::Tail));
        let call = func
            .layout
            .block_insts(b)
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Call)
            .unwrap();
        let InstructionData::Call { func_ref, .. } = func.dfg.insts[call] else {
            unreachable!()
        };
        func.dfg.ext_funcs[func_ref].signature = sr;
        assert_eq!(run(&mut func, &Default::default(), Target::aarch64()), 0);
        assert_eq!(count(&func, b, Opcode::Call), 1);
    }

    #[test]
    fn stack_arguments_are_not_register_only() {
        let mut s = Signature::new(CallConv::SystemV);
        for _ in 0..9 {
            s.params.push(AbiParam::new(I64));
        }
        assert!(!reg_only(&s, Target::aarch64()));
        s.params.pop();
        assert!(reg_only(&s, Target::aarch64()));
    }
}
