// Stanza `incrxfacts` (test.sh): an optimized `-Cincremental` build, then
// rebuilds after edits to `a::f` alone, so rustc reuses `b`'s CGU. The
// xfacts merge used to park a stage-B job on the reused CGU's ordinal,
// which never submits: the second build hung. The script makes the edits
// (`EDIT_MUL`, then `EDIT_PANIC`).
mod a {
    #[inline(never)]
    pub fn f(x: u32) -> u32 {
        // EDIT_PANIC
        let mut s = x;
        for i in 0..x % 7 {
            s = s.wrapping_mul(31).wrapping_add(i); // EDIT_MUL
        }
        s
    }
}
mod b {
    pub struct G;
    impl Drop for G {
        fn drop(&mut self) {
            println!("drop G");
        }
    }
    #[inline(never)]
    pub fn g(x: u32) -> u32 {
        let _g = G;
        crate::a::f(x)
    }
}
fn main() {
    let x: u32 = std::env::args().count() as u32 + 6;
    let r = std::panic::catch_unwind(|| b::g(x));
    println!("result {:?}", r.is_ok());
}
