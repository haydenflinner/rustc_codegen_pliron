//! `bufpool`: a dropped table's buffer goes to the next table of the same
//! element layout, empty, and `release` frees everything
//! (docs/history/2026-12-23-table-reuse.md).

use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::Value;
use pliron_clif_opt::bufpool;
use pliron_clif_opt::vmap::VMap;

#[test]
fn a_given_buffer_goes_to_the_next_request_of_its_layout_empty() {
    bufpool::release();
    let mut v: Vec<u64> = Vec::with_capacity(8192);
    v.extend(0..8192u64);
    let p = v.as_ptr();
    bufpool::give(v);
    assert_eq!(bufpool::held_bytes(), 8192 * 8);

    // Too small to pool: a plain allocation, the pool keeps its buffer.
    let small: Vec<u64> = bufpool::take(100);
    assert!(small.capacity() >= 100);
    assert_eq!(bufpool::held_bytes(), 8192 * 8);

    // Another alignment: not served from the pool.
    let other: Vec<u32> = bufpool::take(9000);
    assert_ne!(other.as_ptr().cast::<u8>(), p.cast::<u8>());
    assert_eq!(bufpool::held_bytes(), 8192 * 8);

    // The same layout: the pooled allocation, with nothing in it.
    let got: Vec<u64> = bufpool::take(5000);
    assert_eq!(got.as_ptr(), p);
    assert_eq!(got.len(), 0);
    assert_eq!(got.capacity(), 8192);
    assert_eq!(bufpool::held_bytes(), 0);

    // More than the buffer holds: not this buffer.
    bufpool::give(got);
    let big: Vec<u64> = bufpool::take(10_000);
    assert_ne!(big.as_ptr(), p);
    assert!(big.capacity() >= 10_000);
    bufpool::release();
    assert_eq!(bufpool::held_bytes(), 0);
}

#[test]
fn a_dropped_vmap_hands_its_slots_to_the_next_one_with_no_stale_entries() {
    bufpool::release();
    let mut m: VMap<u64> = VMap::default();
    for i in 0..20_000 {
        m.insert(Value::new(i), i as u64);
    }
    drop(m);
    assert!(bufpool::held_bytes() > 0);
    let mut m2: VMap<u64> = VMap::default();
    m2.insert(Value::new(19_999), 7);
    assert_eq!(m2.len(), 1);
    assert_eq!(m2.get(&Value::new(19_999)), Some(&7));
    for i in 0..19_999 {
        assert_eq!(m2.get(&Value::new(i)), None, "slot {i} leaked from the dropped map");
    }
    assert_eq!(m2.iter().count(), 1);
    bufpool::release();
}
