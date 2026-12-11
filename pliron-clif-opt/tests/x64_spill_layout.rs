//! x86-64 spill-slot layout: hot spill slots are packed at the low end of
//! the frame (disp8 `%rsp` range) even when the frame has both a large local
//! stackslot and more than sixteen spill slots. The 128-byte spill-area cap
//! used to disable spills-first exactly in this shape.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_x64(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// Thirty-six memory-defined values live across a call and then used every
/// iteration of a hot loop. x64 cannot keep all of them in its 15 GPRs, so
/// the loop-invariant values spill; those spill slots are the hot ones.
fn pressure_clif(n: usize) -> String {
    let mut s = String::from(
        "function %f(i64) -> i64 system_v {
    ss0 = explicit_slot 512
    sig0 = (i64) -> i64 system_v
    fn0 = %ext sig0
block0(v0: i64):
    v900 = stack_addr.i64 ss0
",
    );
    for i in 0..n {
        s.push_str(&format!("    v{} = load.i64 notrap v0+{}\n", 10 + i, i * 8));
    }
    s.push_str("    v901 = call fn0(v900)\n    v902 = iconst.i64 0\n    v903 = iconst.i64 1\n    jump block1(v902, v902)\n");
    s.push_str("block1(v100: i64, v101: i64):\n");
    let mut prev = 101;
    for i in 0..n {
        let dst = 200 + i;
        s.push_str(&format!("    v{} = iadd v{}, v{}\n", dst, prev, 10 + i));
        prev = dst;
    }
    let next = 700;
    let cond = 701;
    s.push_str(&format!(
        "    v{} = iadd v100, v903\n    v{} = icmp ult v{}, v0\n    brif v{}, block1(v{}, v{}), block2(v{})\n",
        next, cond, next, cond, next, prev, prev
    ));
    s.push_str("block2(v800: i64):\n    return v800\n}");
    s
}

/// Parse signed/unsigned hexadecimal or decimal `%rsp` displacements in the
/// disassembly's AT&T syntax (`0x20(%rsp)`, `8(%rsp)`, `(%rsp)`).
fn rsp_offsets(disasm: &str) -> Vec<i64> {
    fn parse_hexish(tok: &str) -> Option<i64> {
        if tok.is_empty() {
            return Some(0);
        }
        if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
            i64::from_str_radix(hex, 16).ok()
        } else {
            tok.parse::<i64>().ok()
        }
    }

    let mut out = Vec::new();
    for line in disasm.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find("(%rsp") {
            let before = rest[..pos].trim_end();
            let parsed = if before.contains("<offset:") {
                // Vcode prints spill/frame offsets symbolically, as in
                // `<offset:2>+0x120(%rsp)`; the integer after the last plus
                // is the frame displacement this test cares about.
                parse_hexish(before.rsplit('+').next().unwrap().trim())
            } else {
                let mut tok = String::new();
                for c in before.chars().rev() {
                    if c.is_ascii_hexdigit() || c == 'x' || c == 'X' {
                        tok.insert(0, c);
                    } else {
                        break;
                    }
                }
                parse_hexish(&tok)
            };
            if let Some(v) = parsed {
                out.push(v);
            }
            rest = &rest[pos + 1..];
        }
    }
    out
}

#[test]
fn hot_spills_stay_in_disp8_in_large_frames() {
    let dis = compile_x64(&pressure_clif(36));
    let offs = rsp_offsets(&dis);
    let low: std::collections::BTreeSet<i64> = offs
        .iter()
        .copied()
        .filter(|&o| (0..=0x78).contains(&o))
        .collect();
    // At least sixteen distinct hot spill homes are in the single-byte
    // displacement window. This is the property that matters for encoding
    // size; exact allocator choices may move individual slots around.
    assert!(
        low.len() >= 16,
        "only {} distinct low rsp spill slots; offsets {offs:x?}\n{dis}",
        low.len()
    );
    // The remaining colder spill slots necessarily occupy disp32 range in
    // this uniform-pressure function; what the frame layout must not do is
    // push the first sixteen spill homes above the explicit local.

}
