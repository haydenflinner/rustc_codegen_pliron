//! `PLIRON_EHRESUME=1` (`pliron_clif_opt::ehresume`): an invoke of
//! `_Unwind_Resume` whose only handler is a cleanup pad becomes a jump to
//! that pad with the resumed exception; a catch handler, another callee or
//! another table stays.

use cranelift_codegen::ir::{Function, InstructionData, Opcode};

fn parse(s: &str) -> Function {
    cranelift_reader::parse_functions(s).unwrap().remove(0)
}

fn shape(callee: u32, tag: u32) -> String {
    format!(
        "
function %f(i64, i64) system_v {{
    sig0 = (i64) system_v
    fn0 = u0:{callee} sig0
block0(v0: i64, v1: i64):
    try_call fn0(v0), sig0, block1, [ tag{tag}: block2(v1, exn0) ]
block1:
    trap user250
block2(v2: i64, v3: i64):
    return
}}"
    )
}

fn names() -> Vec<String> {
    vec!["_Unwind_Resume".into(), "other".into()]
}

#[test]
fn cleanup_resume_is_a_jump_to_the_pad() {
    let mut f = parse(&shape(0, 0));
    assert_eq!(pliron_clif_opt::ehresume::run(&mut f, &names()), 1);
    let b0 = f.layout.entry_block().unwrap();
    let t = f.layout.last_inst(b0).unwrap();
    let InstructionData::Jump { opcode: Opcode::Jump, destination } = f.dfg.insts[t] else {
        panic!("not a jump:\n{}", f.display());
    };
    let args: Vec<String> = destination.args(&f.dfg.value_lists).map(|a| a.to_string()).collect();
    assert_eq!(args, ["v1", "v0"], "{}", f.display());
}

#[test]
fn catch_or_other_callee_stays() {
    for (callee, tag) in [(0, 1), (1, 0)] {
        let mut f = parse(&shape(callee, tag));
        assert_eq!(pliron_clif_opt::ehresume::run(&mut f, &names()), 0, "callee {callee} tag {tag}");
    }
}
