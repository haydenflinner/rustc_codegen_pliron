// Minimal reproducer for rapier-a306004de244 SIGILL on x86-64 (src/utils.rs:458-479).
// Unwired: keep out of test.sh / harness/gate.py until src/asm.rs handles
// llvm.x86.sse.stmxcsr and llvm.x86.sse.ldmxcsr (currently falls through to `ud2`).
//
// Repro (x86-64 Linux):
//   rustc -O -Zcodegen-backend=.../librustc_codegen_pliron.so tests/repro/x86_stmxcsr_ldmxcsr.rs -o /tmp/repro_mxcsr
//   /tmp/repro_mxcsr   # exits 132 (SIGILL) in __pliron_llvm_x86_sse_stmxcsr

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
