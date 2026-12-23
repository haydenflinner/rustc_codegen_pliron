//! tailrec moves the entry block into a loop header and renames the entry
//! params to the header's. A use that reaches an entry param through a
//! value alias (`v2 -> v0`, as lowering leaves them) must be renamed too:
//! left on the entry param, the loop re-reads the first call's argument on
//! every trip and never ends. regex-automata 0.4.16's
//! `hir_can_consume_byte` (`HirKind::Capture` recurses on `capture.sub`,
//! the result `and`-ed into the caller's) hung nushell's `str replace -r
//! '(.+).rb'` at opt-level 1, s and z (2026-12-23).

use cranelift_codegen::ir::{Function, Value};
use cranelift_module::FuncId;

/// Walks a list: `f(p) = if *p == 0 { 1 } else { f(*p) & 1 }`, with the
/// entry block reading `p` through the alias `v2`.
const SRC: &str = "function u0:7(i64, i8) -> i8 tail {
    sig0 = (i64, i8) -> i8 tail
    fn0 = colocated u0:7 sig0
block0(v0: i64, v1: i8):
    v2 -> v0
    v3 = load.i64 notrap v2
    v4 = iconst.i64 0
    v5 = icmp eq v3, v4
    brif v5, block1, block2
block1:
    v6 = iconst.i8 1
    return v6
block2:
    v7 = call fn0(v3, v1)
    v8 = iconst.i8 1
    v9 = band v7, v8
    return v9
}";

fn uses_outside_entry(func: &Function, p: Value) -> usize {
    let entry = func.layout.entry_block().unwrap();
    func.layout
        .blocks()
        .filter(|&b| b != entry)
        .flat_map(|b| func.layout.block_insts(b))
        .map(|i| {
            func.dfg
                .inst_values(i)
                .filter(|&v| func.dfg.resolve_aliases(v) == p)
                .count()
        })
        .sum()
}

#[test]
fn tailrec_renames_uses_through_an_alias_of_an_entry_param() {
    let mut func = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let k = pliron_clif_opt::tailrec::run(&mut func, FuncId::from_u32(7));
    assert_eq!(k, 1, "tailrec did not take the call:\n{}", func.display());
    let entry = func.layout.entry_block().unwrap();
    let p = func.dfg.block_params(entry)[0];
    assert_eq!(
        uses_outside_entry(&func, p),
        0,
        "the loop still reads the entry param:\n{}",
        func.display()
    );
}
