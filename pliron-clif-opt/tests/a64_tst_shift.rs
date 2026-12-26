//! aarch64 `PLIRON_A64_TST_SHIFT=1`: fold `is_nonzero` on
//! `band(ushr(x, s), k)` and `band(ireduce(ushr(x, s)), k)` into
//! `tst x, #(k << s)` and check direct single-use (`value_single_direct_use`)
//! so multi-use `select` chains (`acc = select(cond, acc + v, acc)`) still
//! fuse into `tst`.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_disasm(clif: &str) -> String {
    if std::env::var_os("PLIRON_A64_TST_SHIFT").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_TST_SHIFT", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup("aarch64-unknown-linux-gnu".parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn select_chain_fuses_shift_mask_to_tst() {
    // Two chained conditional accumulations matching `FilterConsumer`:
    // `(v >> 7) & 3 != 0 ? acc + (v >> 7) : acc`. The first `select` result
    // has 2 uses (`iadd` + second `select`), which previously made transitive
    // `value_has_multiple_uses` reject `band -> tst`, and left dead `lsr`s.
    let clif = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 7
    v4 = iconst.i32 3
    v5 = ushr v0, v3
    v6 = ireduce.i32 v5
    v7 = band v6, v4
    v8 = iadd v2, v5
    v9 = select v7, v8, v2
    v10 = ushr v1, v3
    v11 = ireduce.i32 v10
    v12 = band v11, v4
    v13 = iadd v9, v10
    v14 = select v12, v13, v9
    return v14
}";
    let asm = compile_disasm(clif);
    let tst_384 = asm
        .lines()
        .filter(|l| l.contains("ands xzr,") && l.contains("#384"))
        .count();
    let lsr_cnt = asm
        .lines()
        .filter(|l| l.trim_start().starts_with("lsr "))
        .count();
    let and_cnt = asm
        .lines()
        .filter(|l| l.trim_start().starts_with("and "))
        .count();
    assert_eq!(
        tst_384, 2,
        "expected both chained selects to emit `ands xzr, x, #384`:\n{asm}"
    );
    assert_eq!(
        lsr_cnt, 0,
        "expected standalone `lsr` instructions to disappear:\n{asm}"
    );
    assert_eq!(
        and_cnt, 0,
        "expected standalone `and` instructions to disappear:\n{asm}"
    );
}

#[test]
fn multi_use_band_or_non_immlogic_does_not_duplicate() {
    // `v7` has TWO direct uses (`select` and `uextend` returned via add), so
    // it must stay materialized as `and` instead of emitting both `and` and `tst`.
    let clif = "
function %shared(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i64 7
    v4 = iconst.i32 3
    v5 = ushr v0, v3
    v6 = ireduce.i32 v5
    v7 = band v6, v4
    v8 = iadd v1, v5
    v9 = select v7, v8, v1
    v10 = uextend.i64 v7
    v11 = iadd v9, v10
    return v11
}";
    let asm = compile_disasm(clif);
    let tst_384 = asm
        .lines()
        .filter(|l| l.contains("ands xzr,") && l.contains("#384"))
        .count();
    assert_eq!(
        tst_384, 0,
        "multi-direct-use band must not emit a duplicate shifted tst:\n{asm}"
    );
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn jit_verifies_shifted_tst_edge_cases() {
    // Verify execution semantics including high-bit truncation (`(0xff << 60)` ->
    // bits 60..63 only) and i64->i32 ireduce shift-masking.
    let clif = "
function %edge(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 60
    v3 = iconst.i32 255
    v4 = iconst.i64 7
    v5 = iconst.i32 3
    v6 = iconst.i64 100
    v7 = iconst.i64 1
    v8 = ushr v0, v2
    v9 = ireduce.i32 v8
    v10 = band v9, v3
    v11 = select v10, v6, v1
    v12 = ushr v0, v4
    v13 = ireduce.i32 v12
    v14 = band v13, v5
    v15 = iadd v11, v7
    v16 = select v14, v15, v11
    return v16
}";
    if std::env::var_os("PLIRON_A64_TST_SHIFT").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_TST_SHIFT", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    let code = ctx
        .compile(&*isa, &mut ControlPlane::default())
        .unwrap()
        .code_buffer()
        .to_vec();

    unsafe {
        unsafe extern "C" {
            fn mmap(
                addr: *mut u8,
                len: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                off: isize,
            ) -> *mut u8;
            fn munmap(addr: *mut u8, len: usize) -> i32;
            fn pthread_jit_write_protect_np(enabled: i32);
            fn sys_icache_invalidate(start: *mut u8, len: usize);
        }
        let len = code.len().max(4096);
        let mem = mmap(std::ptr::null_mut(), len, 1 | 2 | 4, 0x1000 | 0x0002 | 0x0800, -1, 0);
        assert!(!mem.is_null() && mem as isize != -1);
        pthread_jit_write_protect_np(0);
        std::ptr::copy_nonoverlapping(code.as_ptr(), mem, code.len());
        pthread_jit_write_protect_np(1);
        sys_icache_invalidate(mem, code.len());
        let f: extern "C" fn(u64, u64) -> u64 = std::mem::transmute(mem);
        for &(x, base) in &[
            (0u64, 5u64),
            (0x0000_0000_0000_0080, 5),
            (0x0000_0000_0000_0100, 5),
            (0x0000_0000_0000_0180, 5),
            (0x0000_0000_0000_027f, 5),
            (0x1000_0000_0000_0000, 5),
            (0xf000_0000_0000_0080, 5),
            (0x0fff_ffff_ffff_fd7f, 5),
        ] {
            let step1 = if (((x >> 60) as u32) & 255) != 0 { 100 } else { base };
            let want = if (((x >> 7) as u32) & 3) != 0 { step1 + 1 } else { step1 };
            assert_eq!(f(x, base), want, "mismatch for x={x:#x} base={base}");
        }
        munmap(mem, len);
    }
}
