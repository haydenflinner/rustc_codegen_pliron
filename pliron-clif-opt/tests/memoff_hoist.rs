//! `PLIRON_MEMOFF_HOIST=1`: in `clifpeep::lcse_facts_target`, on targets
//! without `[base + idx + disp]` addressing (aarch64), `memoff_nest` must not
//! peel a loop-invariant `base + k` out of `(base + k) + idx` inside a loop.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, InstructionData, MemFlagsData, types};
use cranelift_codegen::isa::CallConv;
use pliron_cfg::target::Target;
use pliron_clif_opt::clifpeep;
use pliron_clif_opt::vfacts::VFacts;

fn make_loop(hoisted: bool) -> Function {
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64)); // base
    f.signature.params.push(AbiParam::new(types::I64)); // idx
    f.signature.params.push(AbiParam::new(types::I64)); // n
    f.signature.returns.push(AbiParam::new(types::I8));

    let entry = f.dfg.make_block();
    let header = f.dfg.make_block();
    let exit = f.dfg.make_block();
    f.layout.append_block(entry);
    f.layout.append_block(header);
    f.layout.append_block(exit);

    let base = f.dfg.append_block_param(entry, types::I64);
    let idx0 = f.dfg.append_block_param(entry, types::I64);
    let n = f.dfg.append_block_param(entry, types::I64);

    let idx = f.dfg.append_block_param(header, types::I64);
    let acc = f.dfg.append_block_param(header, types::I8);
    let res = f.dfg.append_block_param(exit, types::I8);

    let mut cur = FuncCursor::new(&mut f).at_bottom(entry);
    let k16 = cur.ins().iconst(types::I64, 16);
    let tbl_pre = if hoisted {
        Some(cur.ins().iadd(base, k16))
    } else {
        None
    };
    let z8 = cur.ins().iconst(types::I8, 0);
    cur.ins().jump(header, &[idx0.into(), z8.into()]);

    cur.goto_bottom(header);
    let tbl = match tbl_pre {
        Some(t) => t,
        None => cur.ins().iadd(base, k16),
    };
    let addr = cur.ins().iadd(tbl, idx);
    let byte = cur.ins().load(types::I8, MemFlagsData::new(), addr, 0);
    let sum = cur.ins().iadd(acc, byte);
    let one = cur.ins().iconst(types::I64, 1);
    let next = cur.ins().iadd(idx, one);
    let cond = cur.ins().icmp(IntCC::UnsignedLessThan, next, n);
    cur.ins()
        .brif(cond, header, &[next.into(), sum.into()], exit, &[sum.into()]);

    cur.goto_bottom(exit);
    cur.ins().return_(&[res]);
    f
}

fn load_offset(f: &Function) -> i32 {
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if let InstructionData::Load { offset, .. } = f.dfg.insts[i] {
                return offset.into();
            }
        }
    }
    panic!("no load instruction found");
}

#[test]
fn preserves_hoisted_base_plus_k_on_aarch64() {
    let mut f = make_loop(true);
    clifpeep::lcse_facts_target(&mut f, &VFacts::default(), Target::aarch64());
    assert_eq!(load_offset(&f), 0, "expected hoisted base+16 preserved:\n{f}");
}

#[test]
fn still_nests_on_x86_64() {
    let mut f = make_loop(true);
    clifpeep::lcse_facts_target(&mut f, &VFacts::default(), Target::x86_64());
    assert_eq!(load_offset(&f), 16, "expected x86-64 nested offset:\n{f}");
}

#[test]
fn still_nests_in_loop_base_plus_k_on_aarch64() {
    let mut f = make_loop(false);
    clifpeep::lcse_facts_target(&mut f, &VFacts::default(), Target::aarch64());
    assert_eq!(load_offset(&f), 16, "expected in-loop nested offset:\n{f}");
}
