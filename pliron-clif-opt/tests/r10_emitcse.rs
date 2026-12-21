#[test]
fn r10_emitcse_recognizes_remat_on_shared_slot() {
    let (remat_hit, plain_hit, outside_hit) =
        cranelift_codegen::pliron_emitcse_shared_slot_selftest();
    assert!(remat_hit, "remat reload sharing a non-dead slot must be recognized");
    assert!(!plain_hit, "plain reload sharing the slot must not be treated as remat");
    assert!(!outside_hit, "edit pointer outside regalloc.edits must return false");
}
