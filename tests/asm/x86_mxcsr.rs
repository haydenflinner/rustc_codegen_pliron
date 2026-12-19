// Regression test for rapier-a306004de244 SIGILL on x86-64 (src/utils.rs:458-479).
// Wired into test.sh (t_asm): verifies src/asm.rs implements llvm.x86.sse.stmxcsr
// and llvm.x86.sse.ldmxcsr instead of falling through to `ud2` (no-op outside x86/x86_64).

#[allow(deprecated)]
fn main() {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    unsafe {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::{_MM_FLUSH_ZERO_ON, _mm_getcsr, _mm_setcsr};
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::{_MM_FLUSH_ZERO_ON, _mm_getcsr, _mm_setcsr};
        let orig = _mm_getcsr();
        _mm_setcsr(orig | _MM_FLUSH_ZERO_ON | (1 << 6));
        _mm_setcsr(orig);
    }
}
