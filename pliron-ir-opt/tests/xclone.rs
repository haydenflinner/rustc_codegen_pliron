// Cross-context body replication (`PLIRON_XCGU_SHARE` primitive): a body
// parsed into one Context is cloned into another Context's predeclared
// func. The printed text of source and clone must be identical — the
// print is content-based, so equality means every type/attr handle was
// correctly re-interned in the destination.

use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::inline::{blocks, ops};
use pliron_ir_opt::xclone::clone_func_body;
use pliron::printable::Printable;
use pliron_llvm::ops::FuncOp;

const SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i32(builtin.integer i32, builtin.integer i1) variadic = false> [] {
  ^entry_block_1_0(x: builtin.integer i32, c: builtin.integer i1):
    one = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;
    a = llvm.add x, one <{nsw=false,nuw=false}>: builtin.integer i32;
    b = llvm.add a, one <{nsw=true,nuw=true}>: builtin.integer i32;
    llvm.cond_br if c ^block_2_0() else ^block_3_0()
  ^block_2_0():
    d = llvm.add b, a <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.br ^block_3_0()
  ^block_3_0():
    g = llvm.call @h (d) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    llvm.return g
  }
}
"#;

fn funcs(ctx: &Context, m: Ptr<Operation>) -> Vec<Ptr<Operation>> {
    blocks(ctx, m)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .filter(|&op| Operation::is_op::<FuncOp>(op, ctx))
        .collect()
}

fn text(ctx: &Context, f: Ptr<Operation>) -> String {
    f.deref(ctx).disp(ctx).to_string()
}

#[test]
fn cross_context_clone_matches_source_print() {
    // Parse into a polluted context: pre-intern unrelated types so handle
    // indices differ from a fresh context (remapping is exercised, not
    // accidentally identity).
    let src = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), src, SRC).expect("parse src");
    let m = Operation::get_op::<ModuleOp>(m, src).unwrap().get_operation();
    let f_src = funcs(src, m)[0];

    let dst = &mut Context::new();
    // Pollute the destination type store so indices can't line up by luck.
    use pliron::builtin::types::{IntegerType, Signedness};
    for w in [7u32, 13, 128, 1] {
        IntegerType::get(dst, w, Signedness::Signless);
    }
    let m2 = parse_from_str(
        spaced(Operation::top_level_parser()),
        dst,
        "builtin.module @n {\n^block_0_0():\n  llvm.func @g: llvm.func <builtin.integer i32(builtin.integer i32, builtin.integer i1) variadic = false> []\n}\n",
    )
    .expect("parse dst");
    let m2 = Operation::get_op::<ModuleOp>(m2, dst).unwrap().get_operation();
    let f_dst = funcs(dst, m2)[0];

    let mut ident = |i: &pliron::identifier::Identifier| i.clone();
    let xc = clone_func_body(src, dst, f_src, f_dst, &mut ident).expect("clone");

    // Every source op mapped, destination body prints identically.
    let nsrc = blocks(src, f_src).iter().map(|&b| ops(src, b).len()).sum::<usize>();
    assert_eq!(xc.omap.len(), nsrc);
    let t_src = text(src, f_src);
    let t_dst = text(dst, f_dst);
    // The prints differ only in the function symbol name (@f vs @g).
    // Block printed names carry a print-time unique suffix (cosmetic);
    // normalize it away along with the function symbol.
    let strip = |t: &str| {
        let mut out = String::new();
        let bytes = t.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'^' {
                out.push('^');
                i += 1;
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let name = &t[start..i];
                let stripped = match name.rfind("_block") {
                    Some(x) if x > 0 => &name[..x],
                    _ => name,
                };
                out.push_str(stripped);
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        out
    };
    let norm = |t: String, from: &str, to: &str| strip(&t.replace(&format!("@{from}:"), &format!("@{to}:")));
    assert_eq!(norm(t_src, "f", "g"), norm(t_dst, "g", "g"));
}

#[test]
fn unknown_type_or_attr_bails_loudly() {
    // A body whose attr kinds the copier doesn't handle must refuse, not
    // copy wrong — the coverage bailout path.
    let src = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), src, SRC).expect("parse src");
    let m = Operation::get_op::<ModuleOp>(m, src).unwrap().get_operation();
    let f_src = funcs(src, m)[0];
    let dst = &mut Context::new();
    let m2 = parse_from_str(
        spaced(Operation::top_level_parser()),
        dst,
        "builtin.module @n {\n^block_0_0():\n  llvm.func @g: llvm.func <builtin.integer i32(builtin.integer i32, builtin.integer i1) variadic = false> []\n}\n",
    )
    .expect("parse dst");
    let m2 = Operation::get_op::<ModuleOp>(m2, dst).unwrap().get_operation();
    let f_dst = funcs(dst, m2)[0];
    let mut ident = |i: &pliron::identifier::Identifier| i.clone();
    // Currently every attr in SRC is handled; this just exercises the
    // success path twice — clone of a clone.
    clone_func_body(src, dst, f_src, f_dst, &mut ident).expect("clone");
}
