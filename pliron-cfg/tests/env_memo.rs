//! A memoized knob must land in every step-cache read window, not only in
//! the one open when the memo first ran (`EnvMemo`). With a plain
//! `LazyLock` the second window does not name the knob, and a cache entry
//! made under one value of it would hit under another.

static PLAIN: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_TEST_MEMO_PLAIN", "1"));
static MEMO: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_TEST_MEMO", "1"));

fn window(f: impl FnOnce()) -> Vec<String> {
    assert!(pliron_cfg::reads_begin());
    f();
    pliron_cfg::reads_take().into_keys().collect()
}

#[test]
fn env_memo_records_its_read_in_every_window() {
    // SAFETY: the only test in this binary; set before the first `config()`.
    unsafe {
        std::env::set_var("PLIRON_TEST_MEMO", "1");
        std::env::set_var("PLIRON_TEST_MEMO_PLAIN", "1");
    }
    for _ in 0..2 {
        let r = window(|| assert!(*MEMO));
        assert_eq!(r, ["PLIRON_TEST_MEMO"], "EnvMemo read not recorded");
    }
    // Outside a window the memo is read without recording anything.
    assert!(*MEMO);
    // The bug EnvMemo fixes: a LazyLock records only on its first run.
    assert_eq!(window(|| assert!(*PLAIN)), ["PLIRON_TEST_MEMO_PLAIN"]);
    assert!(window(|| assert!(*PLAIN)).is_empty());
}
