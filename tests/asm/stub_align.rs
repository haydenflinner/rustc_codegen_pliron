// Standalone repro for the tokio-1.54.1 SIGILL crash on aarch64-apple-darwin.
//
// Root cause: `push_stub` in `src/asm.rs:296` emits Mach-O stubs directly into
// `__TEXT,__text,regular,pure_instructions` without `.p2align 2` (unlike lines
// 267/273). When preceded in the same text stream by odd-sized inline bytes
// (in tokio: 43 bytes ending at `0x10002742b` before `___pliron_llvm_aarch64_isb`),
// the stub lands at an unaligned address (`mod 4 != 0`). AArch64 `bl` truncates
// the low 2 bits and executes garbage -> SIGILL (signal 4).
//
// Introduced in `fa55db79` (longstanding Mach-O support).
// NOT wired into `test.sh` so `main` stays green until the codegen lane fixes it.
//
// Repro:
//   rustc -O -Zcodegen-backend=<dylib> tests/repro/tokio_isb_align.rs -o /tmp/tk && /tmp/tk
//   # Actual under pliron (86364df5): exit -4 (SIGILL); ___pliron_llvm_aarch64_isb at 0x...9e1.
//   # Note: stock rustc/LLVM rejects unaligned inline `.byte 0x42` ("fixup not sufficiently aligned"),
//   # whereas in real tokio-1.54.1 the odd-length bytes (43 B at 0x100027400..0x10002742b)
//   # came from inside the CGU's own emitted `__TEXT,__text` stream before `push_stub` appended
//   # `___pliron_llvm_aarch64_isb` with no `.p2align 2`.

#[inline(never)]
#[allow(dead_code)]
fn odd_bytes_before_stub() {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        // Never called: only emits an odd-length byte into `__TEXT,__text`.
        if core::hint::black_box(false) {
            core::arch::asm!(".byte 0x42");
        }
    }
}

fn main() {
    odd_bytes_before_stub();
    std::hint::spin_loop();
    println!("ok");
}
