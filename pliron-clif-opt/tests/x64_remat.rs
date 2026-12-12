//! x86-64 rematerialization and shrink-wrapping hooks.
#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_x64(clif: &str, opt: &str) -> (Vec<u8>, String) {
    unsafe {
        std::env::set_var("PLIRON_REMAT", "1");
        std::env::set_var("PLIRON_REMAT_STORE", "1");
        std::env::set_var("PLIRON_RA2_REMATW", "1");
        std::env::set_var("PLIRON_SHRINKWRAP", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", opt).unwrap();
    b.set("unwind_info", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let code = ctx.compiled_code().unwrap();
    (code.code_buffer().to_vec(), code.vcode.clone().unwrap_or_default())
}

fn syms_across_call(n: usize) -> String {
    let gvs: String = (0..n).map(|i| format!("    gv{} = symbol userextname{}\n", i, i)).collect();
    let defs: String = (0..n).map(|i| format!("    v1{:02} = symbol_value.i64 gv{}\n", i, i)).collect();
    let mut prev = "v5".to_string();
    let mut uses = String::new();
    for i in 0..n {
        uses.push_str(&format!("    v2{:02} = iadd {}, v1{:02}\n", i, prev, i));
        prev = format!("v2{:02}", i);
    }
    format!(
        "function %f(i64, i64) -> i64 system_v {{
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
{gvs}block0(v0: i64, v1: i64):
{defs}    v3 = iconst.i64 0
    jump block1(v3, v3)
block1(v30: i64, v31: i64):
    v5 = call fn0(v30)
{uses}    v40 = iadd v31, {prev}
    v41 = iconst.i64 1
    v42 = iadd v30, v41
    v43 = icmp ult v42, v1
    brif v43, block1(v42, v40), block2(v40)
block2(v50: i64):
    return v50
}}"
    )
}

fn consts_across_call(n: usize) -> String {
    let defs: String = (0..n)
        .map(|i| format!("    v1{:02} = iconst.i64 {}\n", i, 0x1023_4056_7089_a000u64 + i as u64 * 0x101))
        .collect();
    let mut prev = "v5".to_string();
    let mut uses = String::new();
    for i in 0..n {
        uses.push_str(&format!("    v2{:02} = smin {}, v1{:02}\n", i, prev, i));
        prev = format!("v2{:02}", i);
    }
    format!(
        "function %f(i64, i64) -> i64 system_v {{
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
block0(v0: i64, v1: i64):
{defs}    v3 = iconst.i64 0
    jump block1(v3, v3)
block1(v30: i64, v31: i64):
    v5 = call fn0(v30)
{uses}    v40 = iadd v31, {prev}
    v41 = iconst.i64 1
    v42 = iadd v30, v41
    v43 = icmp ult v42, v1
    brif v43, block1(v42, v40), block2(v40)
block2(v50: i64):
    return v50
}}"
    )
}

fn slots_across_call(n: usize) -> String {
    let slots: String = (0..n).map(|i| format!("    ss{} = explicit_slot 64\n", i)).collect();
    let defs: String = (0..n).map(|i| format!("    v1{:02} = stack_addr.i64 ss{}\n", i, i)).collect();
    let mut prev = "v5".to_string();
    let mut uses = String::new();
    for i in 0..n {
        uses.push_str(&format!("    v2{:02} = iadd {}, v1{:02}\n", i, prev, i));
        prev = format!("v2{:02}", i);
    }
    format!(
        "function %f(i64, i64) -> i64 system_v {{
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
{slots}block0(v0: i64, v1: i64):
{defs}    v3 = iconst.i64 0
    jump block1(v3, v3)
block1(v30: i64, v31: i64):
    v5 = call fn0(v30)
{uses}    v40 = iadd v31, {prev}
    v41 = iconst.i64 1
    v42 = iadd v30, v41
    v43 = icmp ult v42, v1
    brif v43, block1(v42, v40), block2(v40)
block2(v50: i64):
    return v50
}}"
    )
}


fn vector_zeros_across_call(n: usize) -> String {
    let mut entry = String::new();
    let mut first_args = String::new();
    let mut params = String::new();
    let mut stores = String::new();
    let mut back_args = String::new();
    for i in 0..n {
        let z = 10 + i;
        let bp = 110 + i;
        entry.push_str(&format!("    v{z} = vconst.i64x2 const0\n"));
        first_args.push_str(&format!(", v{z}"));
        params.push_str(&format!(", v{bp}: i64x2"));
        stores.push_str(&format!("    store notrap v{bp}, v101+{}\n", i * 16));
        back_args.push_str(&format!(", v{bp}"));
    }
    format!(
        "function %f(i64, i64) -> i64 system_v {{
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
    const0 = 0x00000000000000000000000000000000
block0(v0: i64, v1: i64):
{entry}    v6 = iconst.i64 1000
    jump block1(v0, v1{first_args})
block1(v100: i64, v101: i64{params}):
    v200 = call fn0(v100)
{stores}    v201 = iconst.i64 1
    v202 = iadd v200, v201
    v203 = icmp ult v202, v6
    brif v203, block1(v202, v101{back_args}), block2(v202)
block2(v300: i64):
    return v300
}}"
    )
}

const ZERO_SELECT_PRESSURE: &str = "
function %f(i64, i64, i64, i64, i64, i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64):
    v10 = iconst.i64 0
    v11 = iconst.i64 0x1020304050607080
    v12 = iconst.i64 0x1121314151617181
    v13 = iconst.i64 0x1222324252627282
    v14 = iconst.i64 0x1323334353637383
    v15 = iconst.i64 0x1424344454647484
    v16 = iconst.i64 0x1525354555657585
    v17 = iconst.i64 0x1626364656667686
    v18 = iconst.i64 0x1727374757677787
    jump block1(v0, v1, v2, v3, v4, v5)
block1(v20: i64, v21: i64, v22: i64, v23: i64, v24: i64, v25: i64):
    v30 = call fn0(v20)
    v31 = icmp ult v30, v21
    v32 = select v31, v10, v30
    v40 = smin v32, v11
    v41 = smin v40, v12
    v42 = smin v41, v13
    v43 = smin v42, v14
    v44 = smin v43, v15
    v45 = smin v44, v16
    v46 = smin v45, v17
    v47 = smin v46, v18
    v50 = iadd v21, v42
    v51 = iadd v22, v43
    v52 = iadd v23, v44
    v53 = iadd v24, v45
    v54 = iadd v25, v46
    v55 = iadd v50, v51
    v56 = iadd v52, v53
    v57 = iadd v54, v55
    v58 = iadd v56, v57
    v59 = iadd v58, v47
    v60 = iconst.i64 1
    v61 = iadd v20, v60
    v62 = icmp ult v61, v6
    brif v62, block1(v61, v50, v51, v52, v53, v54), block2(v59)
block2(v70: i64):
    return v70
}";

const EARLY: &str = "function %f(i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = %g sig0
block0(v0: i64, v1: i64):
    v2 = load.i64 notrap v0
    v3 = load.i64 notrap v0+8
    v4 = icmp eq v2, v3
    brif v4, block2(v1), block1
block1:
    v5 = call fn0(v2)
    v6 = call fn0(v5)
    v7 = iadd v6, v3
    v8 = iadd v7, v1
    jump block2(v8)
block2(v9: i64):
    return v9
}";

fn is_label(l: &str) -> bool {
    let t = l.trim();
    t.starts_with("block") && t.split(';').next().is_some_and(|h| h.trim_end().ends_with(':'))
}

/// The vcode block containing the first call.
fn call_block(asm: &str) -> String {
    let lines: Vec<&str> = asm.lines().collect();
    let call = lines
        .iter()
        .position(|l| l.trim_start().starts_with("call"))
        .expect("call");
    let start = (0..call).rev().find(|&i| is_label(lines[i])).unwrap_or(0);
    let end = (call + 1..lines.len()).find(|&i| is_label(lines[i])).unwrap_or(lines.len());
    lines[start..end].join("\n")
}

/// Register-memory moves involving RSP (the remat shapes use `lea` for the
/// rematerialized address itself, so count only movs here).
fn rsp_movs(body: &str) -> usize {
    body.lines()
        .filter(|l| {
            let t = l.trim_start();
            (t.starts_with("movq ") || t.starts_with("movl ")) && t.contains("(%rsp)")
        })
        .count()
}

#[test]
fn symbol_addresses_rematerialize_in_loop() {
    let n = 18;
    let (_, a) = compile_x64(&syms_across_call(n), "none");
    let body = call_block(&a);
    let remats = body
        .lines()
        .filter(|l| l.contains("load_ext_name userextname"))
        .count();
    assert!(remats >= 12, "only {remats} in-loop symbol remats:\n{body}");
    assert!(
        rsp_movs(&body) <= 4,
        "symbol spill reloads/stores survived in the loop ({}):\n{body}",
        rsp_movs(&body)
    );
}

#[test]
fn integer_constants_rematerialize_in_loop() {
    let (_, a) = compile_x64(&consts_across_call(18), "none");
    let body = call_block(&a);
    let movabs = body.lines().filter(|l| l.trim_start().starts_with("movabsq $0x102340567089")).count();
    assert!(movabs >= 12, "only {movabs} in-loop constant remats:\n{body}");
    assert!(
        rsp_movs(&body) <= 2,
        "constant spill reloads/stores survived in the loop ({}):\n{body}",
        rsp_movs(&body)
    );
}

#[test]
fn stack_slot_addresses_rematerialize_in_loop() {
    let (_, a) = compile_x64(&slots_across_call(12), "none");
    let body = call_block(&a);
    let leas = body
        .lines()
        .filter(|l| l.trim_start().starts_with("leaq ") && l.contains("(%rsp)"))
        .count();
    assert!(leas >= 6, "only {leas} in-loop frame-address remats:\n{body}");
    assert!(
        rsp_movs(&body) <= 2,
        "frame-address spill reloads/stores survived in the loop ({}):\n{body}",
        rsp_movs(&body)
    );
}


#[test]
fn vector_zeros_rematerialize_in_loop() {
    let (_, a) = compile_x64(&vector_zeros_across_call(24), "none");
    let body = call_block(&a);
    let zeros = body
        .lines()
        .filter(|l| l.trim_start().starts_with("xmm_zero "))
        .count();
    assert!(zeros >= 6, "only {zeros} in-loop vector zero remats:\n{body}");
}

#[test]
fn zero_rematerialization_between_cmp_and_cmov_is_flag_safe() {
    let (_, a) = compile_x64(ZERO_SELECT_PRESSURE, "none");
    let lines: Vec<&str> = a.lines().collect();
    let cmov = lines
        .iter()
        .position(|l| l.trim_start().starts_with("cmovbq"))
        .unwrap_or_else(|| panic!("no cmovb:\n{a}"));
    let cmp = (0..cmov)
        .rev()
        .take(5)
        .find(|&i| lines[i].trim_start().starts_with("cmpq"))
        .unwrap_or_else(|| panic!("no cmp before cmovb:\n{a}"));
    let between = &lines[cmp + 1..cmov];
    assert!(
        !between.iter().any(|l| l.trim_start().starts_with("xorl") || l.trim_start().starts_with("xorq")),
        "flag-clobbering xor zero remat between cmp and cmov:\n{}",
        lines[cmp..=cmov].join("\n")
    );
    assert!(
        between.iter().any(|l| l.trim_start().starts_with("movl $0x0,"))
            || lines[cmov].contains("(%rsp)"),
        "zero neither rematerialized with flag-safe movl nor folded into cmov memory operand:\n{}",
        lines[cmp..=cmov].join("\n")
    );
}

#[test]
fn shrinkwrap_early_return_skips_callee_saves() {
    let (_, a) = compile_x64(EARLY, "speed");
    let lines: Vec<&str> = a
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("unwind"))
        .collect();
    let branch = lines
        .iter()
        .position(|l| l.starts_with("jz ") || l.starts_with("jmp "))
        .unwrap_or_else(|| panic!("no entry branch:\n{a}"));
    for l in &lines[..branch] {
        assert!(
            !l.starts_with("pushq") && !(l.starts_with("subq ") && l.contains("%rsp")),
            "frame setup before the early branch: {l}\n{a}"
        );
    }
    // The save block is the call block: callee saves start there, not at entry.
    let body = call_block(&a);
    assert!(
        body.lines().take(8).any(|l| l.trim_start().starts_with("pushq")),
        "no callee save at the shrink-wrap save point:\n{body}"
    );
    // The first return is the warm early exit and tears down no callee saves.
    let ret = lines.iter().position(|l| *l == "retq").unwrap();
    let ret_label = (0..ret).rev().find(|&i| is_label(lines[i])).unwrap();
    let ret_block = &lines[ret_label..=ret];
    assert!(
        !ret_block.iter().any(|l| l.starts_with("popq") || (l.starts_with("addq ") && l.contains("%rsp"))),
        "early return used the full epilogue:\n{}",
        ret_block.join("\n")
    );
}

#[test]
fn windows_seh_disables_shrinkwrap_for_valid_unwind_info() {
    // Entry block >255 B before the branch to a call block: if shrink-wrapping
    // moved the prologue into the call block on Windows x64, Win64 UNWIND_INFO
    // would fail with CodeTooLarge (SizeOfProlog > 255) and produce invalid SEH
    // unwind metadata across the early return.
    let mut clif = String::from(
        "function %f(i64, i64) -> i64 tail {\n\
         \tsig0 = (i64) -> i64 tail\n\
         \tfn0 = %g sig0\n\
         block0(v0: i64, v1: i64):\n",
    );
    let mut acc = "v0".to_string();
    for i in 0..48 {
        let off = i * 8;
        clif.push_str(&format!("\tv1{i:02} = load.i64 notrap v0+{off}\n"));
        clif.push_str(&format!("\tv2{i:02} = iadd {acc}, v1{i:02}\n"));
        acc = format!("v2{i:02}");
    }
    clif.push_str(&format!(
        "\tv300 = icmp eq {acc}, v1\n\
         \tbrif v300, block2(v1), block1\n\
         block1:\n\
         \tv301 = call fn0({acc})\n\
         \tv302 = call fn0(v301)\n\
         \tv303 = iadd v302, v1\n\
         \tjump block2(v303)\n\
         block2(v304: i64):\n\
         \treturn v304\n\
         }}\n"
    ));

    unsafe {
        std::env::set_var("PLIRON_SHRINKWRAP", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("unwind_info", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64-pc-windows-msvc")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(&clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let code = ctx.compiled_code().unwrap();
    let unwind = code
        .create_unwind_info(&*isa)
        .expect("Windows x64 unwind info must not fail with CodeTooLarge");
    assert!(
        matches!(unwind, Some(cranelift_codegen::isa::unwind::UnwindInfo::WindowsX64(_))),
        "expected WindowsX64 unwind info"
    );
}
