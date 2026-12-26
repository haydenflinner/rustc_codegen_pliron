//! `PLIRON_IVPTR_DEF=1`: replace `ivptr`'s back-edge address def in-place
//! with `p + s` (folding `s` into memory offsets and sinking latch-only defs
//! to the latch block) and shift pre-increment latch `ne` compares in `ivdown`
//! onto the post-decrement counter (`sub; cbnz` with zero live-range copy).

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::pipeline::Analysis;

fn parse(clif: &str) -> Function {
    cranelift_reader::parse_functions(clif).unwrap().remove(0)
}

const SHIFT_CLIF: &str = "
function %shift(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = iconst.i64 2
    v4 = iconst.i64 -4
    v5 = iconst.i64 -2
    v6 = iconst.i64 0
    v7 = iconst.i64 1
    v8 = ishl v1, v3
    v9 = iadd v0, v8
    v10 = iadd v9, v4
    v11 = iadd v1, v5
    jump block1(v6, v10)
block1(v12: i64, v13: i64):
    v14 = isub v11, v12
    v15 = ishl v14, v3
    v16 = iadd v15, v0
    v17 = load.i32 notrap v16
    v18 = icmp ult v2, v17
    brif v18, block2, block3(v13)
block2:
    store.i32 notrap v17, v13
    v19 = icmp ne v12, v11
    v20 = iadd v12, v7
    brif v19, block1(v20, v16), block3(v16)
block3(v21: i64):
    store.i32 notrap v2, v21
    return v21
}";

#[test]
fn descending_shift_loop_reduces_to_pointer_and_countdown() {
    let mut f = parse(SHIFT_CLIF);
    let mut an = Analysis::default();
    let on = std::env::var("PLIRON_IVPTR_DEF").as_deref() != Ok("0");
    if on {
        let n = pliron_clif_opt::ivptr::run_def(&mut f, &mut an);
        assert!(n >= 1, "expected ivptr::run_def to fire");
        let m = pliron_clif_opt::ivdown::run_with(&mut f, &mut an, true);
        assert!(m >= 1, "expected ivdown::run_with to fire");
    } else {
        let _ = pliron_clif_opt::ivptr::run_with(&mut f, &mut an, false);
        let _ = pliron_clif_opt::ivdown::run_with(&mut f, &mut an, false);
    }

    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup("aarch64-unknown-linux-gnu".parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.clone().unwrap();

    // Extract loop blocks (`block1` + `block2` in VCode).
    let loop_asm: String = asm
        .lines()
        .skip_while(|l| !l.contains("; block1"))
        .take_while(|l| !l.contains("; block3"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        loop_asm.contains("cbnz "),
        "expected countdown `cbnz` in shift loop:\n{loop_asm}"
    );
    assert!(
        loop_asm.contains("#-4]!"),
        "expected writeback `[p, #-4]!` in shift loop:\n{loop_asm}"
    );
    assert!(
        !loop_asm.contains("lsl #2") && !loop_asm.contains("LSL 2"),
        "expected no shifted-index load/add left in shift loop:\n{loop_asm}"
    );
    let loop_insns = loop_asm
        .lines()
        .filter(|l| l.starts_with("  ") && !l.trim_start().starts_with("unwind"))
        .count();
    assert!(
        loop_insns <= 9,
        "expected compact shift loop (got {loop_insns} insns):\n{loop_asm}"
    );
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn jit_verifies_descending_shift_execution() {
    let mut f = parse(SHIFT_CLIF);
    let mut an = Analysis::default();
    let _ = pliron_clif_opt::ivptr::run_def(&mut f, &mut an);
    let _ = pliron_clif_opt::ivdown::run_with(&mut f, &mut an, true);

    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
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
        let f: extern "C" fn(*mut u32, usize, u32) -> *mut u32 = std::mem::transmute(mem);

        // Test insertion at beginning, middle, and no-shift (end) for various lengths >= 2.
        for &(init, val, want) in &[
            (&[10u32, 20, 30, 40, 99][..], 5u32, &[5u32, 10, 20, 30, 99][..]),
            (&[10, 20, 30, 40, 99][..], 25u32, &[10, 20, 25, 30, 99][..]),
            (&[10, 20, 30, 40, 99][..], 35u32, &[10, 20, 30, 35, 99][..]),
            (&[10, 20, 30][..], 1u32, &[1, 10, 30][..]),
            (&[10, 20, 30][..], 15u32, &[10, 15, 30][..]),
        ] {
            let mut buf = init.to_vec();
            let idx = buf.len() - 1;
            let hole = f(buf.as_mut_ptr(), idx, val);
            assert_eq!(buf, want, "mismatch for init={init:?} val={val}");
            assert_eq!(*hole, val);
        }
        munmap(mem, len);
    }
}
