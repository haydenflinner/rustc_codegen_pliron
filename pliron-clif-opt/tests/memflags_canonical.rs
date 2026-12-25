//! The step cache keys a function on its serialized stencil, so equal
//! stencils must serialize to equal bytes. `MemFlagsSet` and
//! `AliasRegionSet` keep a `std` `HashMap` reverse index, which the derived
//! `Serialize` wrote in iteration order: a different order in every
//! process, and for every map instance (`RandomState`). A function with
//! several distinct memory flags got a new key on each compile and missed
//! the cache on every identical rebuild
//! (docs/history/2026-12-25-rebuild-front.md). The vendored Cranelift now
//! serializes the ordered entity maps alone and rebuilds the index on read.

use cranelift_codegen::ir::{AliasRegionData, AliasRegionSet, MemFlagsData, MemFlagsSet};

const NAMES: [&str; 6] = ["notrap", "aligned", "readonly", "heap", "table", "can_move"];

/// Every subset of `NAMES` with or without one of four alias regions: 256
/// distinct entries, inserted in one fixed order.
fn build() -> (MemFlagsSet, AliasRegionSet) {
    let mut regions = AliasRegionSet::new();
    let ids: Vec<_> = (0..4u32)
        .map(|u| regions.insert(AliasRegionData { user_id: 100 + u, description: "r".into() }))
        .collect();
    let mut flags = MemFlagsSet::new();
    for mask in 0..(1u32 << NAMES.len()) {
        for r in [None, Some(ids[0]), Some(ids[1]), Some(ids[3])] {
            let mut d = MemFlagsData::new();
            for (i, n) in NAMES.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    let _ = d.set_by_name(n);
                }
            }
            flags.insert_unchecked(d.with_alias_region(r));
        }
    }
    (flags, regions)
}

#[test]
fn equal_sets_serialize_to_equal_bytes() {
    let (f1, r1) = build();
    let (f2, r2) = build();
    assert_eq!(postcard::to_allocvec(&f1).unwrap(), postcard::to_allocvec(&f2).unwrap());
    assert_eq!(postcard::to_allocvec(&r1).unwrap(), postcard::to_allocvec(&r2).unwrap());
}

#[test]
fn the_index_is_rebuilt_on_read() {
    let (f, r) = build();
    let f2: MemFlagsSet = postcard::from_bytes(&postcard::to_allocvec(&f).unwrap()).unwrap();
    let r2: AliasRegionSet = postcard::from_bytes(&postcard::to_allocvec(&r).unwrap()).unwrap();
    for u in 100..104 {
        assert_eq!(r.get(u), r2.get(u));
    }
    assert!(!r2.contains(99));
    // Every entry of the original is found at the same handle in the copy,
    // and inserting one again deduplicates to it.
    let (mut g, _) = build();
    for mask in 0..(1u32 << NAMES.len()) {
        let mut d = MemFlagsData::new();
        for (i, n) in NAMES.iter().enumerate() {
            if mask & (1 << i) != 0 {
                let _ = d.set_by_name(n);
            }
        }
        assert_eq!(f2.get(d), f.get(d));
        assert_eq!(g.insert_unchecked(d), f.get(d).unwrap());
    }
}
