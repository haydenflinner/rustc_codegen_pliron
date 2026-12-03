//! namecanon: v0 crate-disambiguator canonicalization for stepcache
//! keys. Real symbol shapes below were captured from `rustc` object
//! output (see /tmp/v0shapes in the 2026-12-03 stepcache-unlock work).

use pliron_clif_opt::namecanon::Canon;

/// Compile-1 and compile-2 spellings of the same crate's symbols: the
/// disambiguator renames `CsH1_` -> `CsH2_` on ANY edit, everything
/// else stays.
const H1: &str = "CsiTw3bzvxL0m_";
const H2: &str = "Cs4f9Zk2mQxaB_";

fn local1(path: &str) -> String {
    format!("_RNv{H1}6shapes{path}")
}
fn local2(path: &str) -> String {
    format!("_RNv{H2}6shapes{path}")
}

#[test]
fn plain_local_fn_strips_own_hash() {
    let fname = local1("11use_closure");
    let c = Canon::of(&fname);
    assert_eq!(c.apply(&fname), "_RNv\u{1}6shapes11use_closure");
}

#[test]
fn same_logical_fn_canonicalizes_equal_across_edits() {
    // The core stability property: compile 1 and compile 2 differ only
    // in the disambiguator — canonical forms must be byte-identical.
    for path in ["11use_closure", "4main", "5inner9nested_fn"] {
        let c1 = Canon::of(&local1(path));
        let c2 = Canon::of(&local2(path));
        assert_eq!(c1.apply(&local1(path)), c2.apply(&local2(path)), "{path}");
    }
}

#[test]
fn callees_strip_consistently_with_fname() {
    // A caller's key embeds callee symbols; the same rewrite must hit
    // them — including deeper paths and multiple occurrences.
    let fname = local1("5total");
    let c = Canon::of(&fname);
    let callee = local1("6f00001");
    let c2 = Canon::of(&local2("5total"));
    let callee2 = local2("6f00001");
    assert_eq!(c.apply(&callee), c2.apply(&callee2));
    assert!(c.apply(&callee).contains('\u{1}'));
}

#[test]
fn foreign_symbols_keep_their_hash() {
    // Foreign crate hashes are stable key material: never stripped,
    // even though the scan saw the local one.
    let fname = local1("5total");
    let c = Canon::of(&fname);
    let foreign = "_RNvCs3bJEMBXHbwl_4core3ops8function6FnOnce9call_once";
    assert_eq!(c.apply(foreign), foreign);
}

#[test]
fn shim_trailing_instantiating_hash_strips() {
    // std shim instantiated in the local crate: local hash only at the
    // trailing position. Compile-1 vs compile-2 spellings must
    // canonicalize identically.
    let s1 = "_RINvNtCsdnanKjkF2cC_3std2rt10lang_startuECsAAAA1111AAA_6shapes";
    let s2 = "_RINvNtCsdnanKjkF2cC_3std2rt10lang_startuECsBBBB2222BBB_6shapes";
    let c1 = Canon::of(s1);
    let c2 = Canon::of(s2);
    assert_eq!(c1.apply(s1), c2.apply(s2));
    assert!(c1.apply(s1).contains('\u{2}') || c1.apply(s1).contains('\u{1}'));
    // std's own hash must be gone too (it was scanned in fname) — but
    // crucially the canonical form still carries the path structure.
    assert!(c1.apply(s1).contains("lang_start"));
}

#[test]
fn shim_nested_local_type_strips() {
    // Real captured shape: core shim parameterized by a local closure.
    // The local hash appears nested in generic arguments only.
    let mk = |h: &str| {
        format!(
            "_RINvYINtNtNtNtCs3bJEMBXHbwl_4core4iter8adapters3map3MapINtNtNtBc_5slice4iter4IteryENCNv{h}6shapes13std_shim_user0ENtNtNtBa_6traits8iterator8Iterator3sumyEB1n_"
        )
    };
    let s1 = mk(H1);
    let s2 = mk(H2);
    let c1 = Canon::of(&s1);
    let c2 = Canon::of(&s2);
    assert_eq!(c1.apply(&s1), c2.apply(&s2), "nested local hash must strip");
    assert_ne!(c1.apply(&s1), s1, "something must have rewritten");
}

#[test]
fn collision_resistance_what_must_not_merge() {
    let fname = local1("5total");
    let c = Canon::of(&fname);
    // (a) foreign-hash-differing symbols never merge (two versions of
    // a same-named crate in one build).
    let v1 = "_RNvCsV1111111111_5regex7compile";
    let v2 = "_RNvCsV2222222222_5regex7compile";
    assert_ne!(c.apply(v1), c.apply(v2));
    assert_eq!(c.apply(v1), v1, "foreign hash must survive verbatim");
    // (b) same-path local vs foreign same-named crate: local strips,
    // foreign keeps its hash — canonical forms differ. (rustc itself
    // could not link two same-name+same-hash instances, so distinct
    // hashes are the only real case.)
    let foreign_same_name = "_RNvCsX9999999999_6shapes5total";
    assert_ne!(c.apply(&fname), c.apply(foreign_same_name));
    // (c) symbols differing in any non-hash byte never merge.
    let a = local1("6f00001");
    let b = local1("6f00002");
    assert_ne!(c.apply(&a), c.apply(&b));
    // (d) different-length digit runs of the local hash: not the scan
    // pattern (fixed string), so they survive verbatim and differ from
    // the canonical form — no merging across hash widths.
    let longer = "_RNvCsiTw3bzvxL0mAA_6shapes5total";
    assert_ne!(c.apply(&fname), c.apply(longer));
}

#[test]
fn injectivity_over_realistic_batch() {
    let fname = local1("5total");
    let c = Canon::of(&fname);
    let syms = [
        local1("5total"),
        local1("6f00001"),
        local1("5inner9nested_fn"),
        "_RNvCs3bJEMBXHbwl_4core3ops8function6FnOnce9call_once".to_string(),
        "_RINvNtCsdnanKjkF2cC_3std2rt10lang_startuE".to_string(),
        "_ZN6shapes5total17h0123456789abcdefE".to_string(),
        "__pliron_bb0".to_string(),
        "memcpy".to_string(),
    ];
    let mut seen = std::collections::HashSet::new();
    for s in &syms {
        let canon = c.apply(s);
        assert!(seen.insert(canon.into_owned()), "canon collision on {s}");
    }
}

#[test]
fn non_v0_names_are_identity() {
    for name in [
        "memcpy",
        "__pliron_bb0",
        "_ZN6shapes5total17h0123456789abcdefE",
        "",
    ] {
        let c = Canon::of(name);
        assert_eq!(c.apply(name), name);
    }
}

#[test]
fn ident_false_positive_stays_consistent_and_injective() {
    // An identifier whose bytes mimic a crate root: the scan picks it
    // up (extraction is heuristic) — what matters is the rewrite stays
    // consistent for the same input and injective across inputs.
    // `9Cs4abcde_` inside an ident-length-prefixed region.
    let fname = "_RNvCsiTw3bzvxL0m_6shapes9Cs4abcde_x".to_string();
    let c = Canon::of(&fname);
    let again = Canon::of(&fname);
    assert_eq!(c.apply(&fname), again.apply(&fname));
    // A different function whose bytes differ elsewhere must not merge.
    let other = "_RNvCsiTw3bzvxL0m_6shapes9Cs4abcde_y".to_string();
    assert_ne!(c.apply(&fname), Canon::of(&other).apply(&other));
}
