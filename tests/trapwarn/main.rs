// An intrinsic the backend has no lowering for (`vhsubq_u8`, LLVM's
// `llvm.aarch64.neon.uhsub.v16i8`, a `brk #1` stub): the compile must say
// so (a warning naming the intrinsic; an error under
// PLIRON_INTRINSIC_FATAL=1) instead of leaving a SIGTRAP to be found at
// run time. If uhsub gets a lowering, pick another name from
// docs/aarch64-intrinsics.md.
#[cfg(target_arch = "aarch64")]
fn main() {
    use std::arch::aarch64::*;
    if std::env::args().count() > 5 {
        let r = unsafe { vhsubq_u8(vdupq_n_u8(9), vdupq_n_u8(3)) };
        println!("{}", unsafe { vgetq_lane_u8(r, 0) });
    }
    println!("ok");
}
#[cfg(not(target_arch = "aarch64"))]
fn main() {
    println!("ok");
}
