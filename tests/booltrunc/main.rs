// r[verify lower.trunc-i1-mask]
// trunc-to-i1 must always materialize bit 0. rustc's `!range [0,2)` on the
// bool byte load is a logical fact about memory contents, not a guarantee
// about the physical register the value ends up in: here the byte load's
// memory round-trip forwards into a wide-store memcpy source that slotprom
// promotes to `ushr` extraction arithmetic — the same logical byte, dirty
// upper bits. Before the fix the trunc's mask was elided on the bool-range
// premise and the bool left the function with garbage above bit 0 (the
// stage2 `impl_is_of_trait` query-decode miscompile). Runtime behavior is
// correct either way in this harness (callers test byte-precision), so
// test.sh greps the CLIF for the mask.

#[inline(never)]
fn extract(w: u32) -> bool {
    let wide: [u8; 4] = w.to_le_bytes();
    let mut e = [0u8; 3];
    e.copy_from_slice(&wide[0..3]);
    // byte1 as a bool-typed memory load: tagged `!range [0,2)` by rustc.
    unsafe { *(e.as_ptr().add(1) as *const bool) }
}

fn main() {
    // byte1 (the bool) is 0 with nonzero junk in byte2/byte3: a dirty wide
    // reconstruction is nonzero above bit 0.
    let w: u32 = u32::from_le_bytes([0x1d, 0x00, 0xaa, 0xbb]);
    if extract(std::hint::black_box(w)) {
        println!("TRUE (wrong)");
        std::process::exit(1);
    }
    // And byte1 == 1 must still read true.
    let w: u32 = u32::from_le_bytes([0x1d, 0x01, 0xaa, 0xbb]);
    if !extract(std::hint::black_box(w)) {
        println!("false (wrong)");
        std::process::exit(1);
    }
    println!("ok");
}
