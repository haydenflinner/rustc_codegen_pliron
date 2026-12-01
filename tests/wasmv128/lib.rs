// simd128 target-feature hygiene: without `-Ctarget-feature=+simd128` a
// wasm32 module may not contain v128 instructions — engines validating
// without the feature reject it, and the module's own `target_features`
// section (plus the guest's `cfg!(target_feature = "simd128")`) says they
// are absent. The memcpy/memset inline expansion (`mem_chunks` in
// pliron-clif-lower) used 16-byte vector chunks whenever PLIRON_SIMD was
// on, regardless of the feature: constant-size copies compiled to
// v128.load/store and fills to v128.const+store in a module disclaiming
// simd128 (2026-12-01). The stanza counts v128 ops both ways.
#![no_std]

#[unsafe(no_mangle)]
pub unsafe extern "C" fn copy32(dst: *mut u8, src: *const u8) {
    unsafe { core::ptr::copy_nonoverlapping(src, dst, 32) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fill32(dst: *mut u8) {
    unsafe { core::ptr::write_bytes(dst, 7u8, 32) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn copy48(dst: *mut u8, src: *const u8) {
    unsafe { core::ptr::copy_nonoverlapping(src, dst, 48) };
}
