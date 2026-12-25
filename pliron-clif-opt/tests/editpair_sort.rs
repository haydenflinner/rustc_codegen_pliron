//! `PLIRON_EDITPAIR_SORT` (vendored emission): runs of consecutive
//! spills or reloads are sorted by slot so `EDITPAIR` pairs adjacent
//! slots (`stur [sp, #0x50]; stur [sp, #0x30]; stur [sp, #0x58]` into
//! `stp`). The checks live in the vendored crate, whose own tests do not
//! run: which runs may be reordered (distinct slots, distinct registers,
//! nothing but spills or reloads, not past the tail-dup copies).

#[test]
fn editpair_sort_reorders_only_independent_runs() {
    cranelift_codegen::pliron_epsort_selftest();
}
