//! Lint: no `pliron_cfg::DEFAULT_ON` entry may be read via an opt-in
//! `== Ok("1")` check in `vendor/`, because `PassConfig::parse()` does not
//! mutate the OS environment (`std::env::set_var`). Checking `== Ok("1")`
//! silently leaves a `DEFAULT_ON` flag disabled whenever unset.
//!
//! Caught `PLIRON_X64_TWOADDR_ACCUM` (fixed in `cafa75f1`, `-4.19M Ir` on
//! `image`), `PLIRON_STEPSINK`, and `PLIRON_CARRYCMP`.

use std::path::{Path, PathBuf};

fn walk_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            walk_rs(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn vendor_default_on_flags_are_not_checked_as_opt_in() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let vendor_dir = manifest_dir.parent().unwrap().join("vendor");
    let mut files = Vec::new();
    walk_rs(&vendor_dir, &mut files);

    // Flags with known-pending follow-up fixes; remove as each is fixed.
    let known: &[&str] = &["PLIRON_STEPSINK", "PLIRON_CARRYCMP"];

    let mut bad = Vec::new();
    for path in files {
        let Ok(src) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (idx, line) in src.lines().enumerate() {
            let t = line.trim();
            if t.starts_with("//") || !t.contains("PLIRON_") {
                continue;
            }
            if !t.contains("Ok(\"1\")") && !t.contains("== \"1\"") {
                continue;
            }
            for &name in pliron_cfg::DEFAULT_ON {
                if known.contains(&name) {
                    continue;
                }
                let needle = format!("\"{name}\"");
                if t.contains(&needle) && !t.contains("!= Ok(\"0\")") && !t.contains("!= \"0\"") {
                    bad.push(format!("{}:{}: {name}: {t}", path.display(), idx + 1));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "DEFAULT_ON flags checked as opt-in in vendor/ (use != Ok(\"0\")):\n{}",
        bad.join("\n")
    );
}
