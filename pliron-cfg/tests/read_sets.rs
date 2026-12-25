//! Step-cache read windows: a read lands in every open frame (the inner
//! frame's reads reach the outer one when it closes), equal read sets are
//! one interned `ReadSet`, and an `EnvMemo` read in a nested window
//! reaches both frames.

static MEMO: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_TEST_RS_MEMO", "1"));

fn keys(s: &pliron_cfg::ReadSet) -> Vec<(&'static str, Option<&'static str>)> {
    s.pairs.to_vec()
}

#[test]
fn nested_frames_union_and_equal_sets_intern() {
    // SAFETY: the only test in this binary; set before the first `config()`.
    unsafe {
        std::env::set_var("PLIRON_TEST_RS_A", "x");
        std::env::set_var("PLIRON_TEST_RS_MEMO", "1");
    }
    assert!(pliron_cfg::reads_begin());
    let _ = pliron_cfg::env_get("PLIRON_TEST_RS_B");
    assert!(pliron_cfg::reads_begin());
    let _ = pliron_cfg::env_get("PLIRON_TEST_RS_A");
    let _ = pliron_cfg::env_get("PLIRON_TEST_RS_A");
    assert!(*MEMO);
    let inner = pliron_cfg::reads_take_set();
    assert_eq!(
        keys(&inner),
        [("PLIRON_TEST_RS_A", Some("x")), ("PLIRON_TEST_RS_MEMO", Some("1"))]
    );
    let outer = pliron_cfg::reads_take_set();
    assert_eq!(
        keys(&outer),
        [
            ("PLIRON_TEST_RS_A", Some("x")),
            ("PLIRON_TEST_RS_B", None),
            ("PLIRON_TEST_RS_MEMO", Some("1")),
        ]
    );
    // The same reads in another window: the same interned set.
    assert!(pliron_cfg::reads_begin());
    let _ = pliron_cfg::env_get("PLIRON_TEST_RS_MEMO");
    let _ = pliron_cfg::env_get("PLIRON_TEST_RS_A");
    let again = pliron_cfg::reads_take_set();
    assert_eq!(again.id, inner.id);
    assert!(std::sync::Arc::ptr_eq(&again.pairs, &inner.pairs));
    // The memo marks its read in a later window without running again.
    assert!(pliron_cfg::reads_begin());
    assert!(*MEMO);
    assert_eq!(keys(&pliron_cfg::reads_take_set()), [("PLIRON_TEST_RS_MEMO", Some("1"))]);
    // One call site (one remembered lookup) read in an outer window, then
    // in a nested one, then in the outer one again, then in a later
    // window: each frame open at a read gets it, though the lookup skips
    // the bit it already set in the innermost frame.
    fn read_c() {
        let _ = pliron_cfg::env_get("PLIRON_TEST_RS_C");
    }
    let c = [("PLIRON_TEST_RS_C", None)];
    assert!(pliron_cfg::reads_begin());
    read_c();
    read_c();
    assert!(pliron_cfg::reads_begin());
    read_c();
    assert_eq!(keys(&pliron_cfg::reads_take_set()), c);
    read_c();
    assert_eq!(keys(&pliron_cfg::reads_take_set()), c);
    assert!(pliron_cfg::reads_begin());
    assert_eq!(keys(&pliron_cfg::reads_take_set()), []);
    assert!(pliron_cfg::reads_begin());
    read_c();
    assert_eq!(keys(&pliron_cfg::reads_take_set()), c);
    // Outside every window nothing is recorded.
    assert!(*MEMO);
    assert!(pliron_cfg::reads_take().is_empty());
}
