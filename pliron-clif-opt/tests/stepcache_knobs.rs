//! The step cache keys a cached pipeline or step on the `PLIRON_*` reads
//! made while it ran. Two kinds of read escaped that, and a build with a
//! knob changed replayed entries made without it (2026-12-21:
//! `PLIRON_WASM_DIV64=0` and `PLIRON_PUNROLL_COUNTED_WASM=0` gave modules
//! byte-identical to the default):
//!
//! - a knob memoized in a `LazyLock`/`OnceLock`, which records only in the
//!   window open when it first runs: use `pliron_cfg::EnvMemo`;
//! - a knob vendored Cranelift reads inside a step, which never reaches
//!   `pliron_cfg`: list it in `stepcache::VENDOR_KNOBS`.

use std::path::Path;

fn rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

const READERS: &[&str] = &[
    "pliron_cfg::env_",
    "pliron_cfg::pass_enabled",
    "pliron_cfg::unsafe_enabled",
    "pliron_cfg::pgo_knob",
    "config()",
    "std::env::var",
];

#[test]
fn no_lazylock_memo_of_a_knob() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&root, &mut files);
    let mut bad = Vec::new();
    for f in files {
        // The cache's own knobs are not recorded (`pliron_cfg::record`).
        // The compile tier (`codecache.rs`) reads outside every step's
        // window and keys on the whole `PLIRON_*` environment itself.
        if f.ends_with("stepcache.rs") || f.ends_with("codecache.rs") {
            continue;
        }
        let s = std::fs::read_to_string(&f).unwrap();
        let lines: Vec<&str> = s.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            let memo = l.contains("LazyLock::new(") || l.contains(".get_or_init(");
            if !memo {
                continue;
            }
            let init = lines[i..(i + 3).min(lines.len())].join(" ");
            if !READERS.iter().any(|r| init.contains(r)) {
                continue;
            }
            // A memo local to one call is no memo; a reporting knob does
            // not change the output.
            if l.trim_start().starts_with("let ") || init.contains("_DEBUG\"") {
                continue;
            }
            // A memo behind `reads_open()` takes the recording path itself.
            let before = lines[i.saturating_sub(12)..i].join(" ");
            if before.contains("reads_open()") {
                continue;
            }
            bad.push(format!("{}:{}: {}", f.display(), i + 1, l.trim()));
        }
    }
    assert!(bad.is_empty(), "knob memos the step cache cannot see (use pliron_cfg::EnvMemo):\n{}", bad.join("\n"));
}

#[test]
fn vendor_knobs_list_is_complete() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vendor/cranelift-codegen/src");
    let mut files = Vec::new();
    for p in ["opts.rs", "context.rs"] {
        files.push(src.join(p));
    }
    rs_files(&src.join("egraph"), &mut files);
    let mut missing = std::collections::BTreeSet::new();
    for f in files {
        let s = std::fs::read_to_string(&f).unwrap();
        for part in s.split('"').skip(1).step_by(2) {
            let reporting = part.ends_with("DEBUG") || part.ends_with("DBG") || part == "PLIRON_STATS";
            if part.starts_with("PLIRON_")
                && part[7..].chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && !reporting
                && !pliron_clif_opt::stepcache::VENDOR_KNOBS.contains(&part)
            {
                missing.insert(part.to_string());
            }
        }
    }
    assert!(missing.is_empty(), "add to stepcache::VENDOR_KNOBS: {missing:?}");
}
