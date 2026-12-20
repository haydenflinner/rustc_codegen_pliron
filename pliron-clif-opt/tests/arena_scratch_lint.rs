//! Source lint for passes converted to `crate::arena` (`PLIRON_ARENA=1`).
//!
//! 1. Verifies `src/arena.rs` stays on stabilized `core::alloc::Allocator`
//!    (no `#![feature(allocator_api)]` / `#![feature(allocator_ext)]`).
//! 2. Checks every registered converted function span for accidental
//!    reintroduction of global heap scratch constructors (`Vec::new()`,
//!    `vec![`, `FxHashMap::default()`, `FxHashSet::default()`,
//!    `VecDeque::new()`). As `mem-siz` converts more passes, add each
//!    `(file, fn_sig_prefix)` to `CONVERTED_FNS`.

use std::path::Path;

/// `(path relative to pliron-clif-opt, function header prefix)` pairs that
/// must use `crate::arena::{vec_in, map_in, set_in}` for local scratch.
const CONVERTED_FNS: &[(&str, &str)] = &[
    ("src/slotmerge.rs", "fn propagate<"),
    ("src/slotmerge.rs", "fn mark_flow<"),
    ("src/slotmerge.rs", "fn use_flow<"),
    ("src/slotmerge.rs", "fn succ_masks<"),
    ("src/slotmerge.rs", "fn stale_markers("),
    ("src/proots.rs", "pub fn paramize<"),
    ("src/clifpeep.rs", "pub fn webmerge_ctx("),
    ("src/slotprom.rs", "fn run_lt_inner("),
];

const BANNED_CALLS: &[&str] = &[
    "Vec::new()",
    "Vec::with_capacity(",
    "vec![",
    "FxHashMap::default()",
    "FxHashMap::with_capacity_and_hasher(",
    "FxHashSet::default()",
    "FxHashSet::with_capacity_and_hasher(",
    "HashMap::new()",
    "HashSet::new()",
    "VecDeque::new()",
];

fn extract_fn_body<'a>(src: &'a str, prefix: &str) -> &'a str {
    let start = src
        .find(prefix)
        .unwrap_or_else(|| panic!("converted fn `{prefix}` not found"));
    let open = start + src[start..].find('{').expect("fn opening brace");
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=i];
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unclosed brace for `{prefix}`");
}

#[test]
fn arena_module_uses_stable_allocator_api() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = std::fs::read_to_string(root.join("src/arena.rs")).unwrap();
    for line in src.lines() {
        let code = line.split("//").next().unwrap_or("");
        for forbidden in ["feature(allocator_api)", "feature(allocator_ext)"] {
            assert!(
                !code.contains(forbidden),
                "src/arena.rs must not require unstable `{forbidden}`"
            );
        }
    }
}

#[test]
fn converted_arena_fns_do_not_use_global_scratch() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut bad = Vec::new();
    for &(rel, prefix) in CONVERTED_FNS {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        let body = extract_fn_body(&src, prefix);
        for (lno, line) in body.lines().enumerate() {
            if line.contains("arena-return") {
                continue;
            }
            let code = line.split("//").next().unwrap_or("");
            for banned in BANNED_CALLS {
                if code.contains(banned) {
                    bad.push(format!("{rel} {prefix}+{lno}: `{banned}` in `{}`", code.trim()));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "converted arena fns regressed to global scratch:\n{}",
        bad.join("\n")
    );
}
