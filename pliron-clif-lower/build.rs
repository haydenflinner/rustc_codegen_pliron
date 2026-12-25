//! Bake `PLIRON_LOWER_BUILD_ID` into the crate: the compile tier of the
//! step cache (`pliron_clif_opt::codecache`, `PLIRON_CODECACHE`) keys on it
//! next to pliron-clif-opt's `PLIRON_BUILD_ID`. That one covers the
//! vendored Cranelift (the pipeline's steps); a compile also runs this
//! crate's code around `Context::compile` (vector legalization, the thread
//! state it sets) and the vendored regalloc2, which pliron-clif-opt's
//! steps never call. A stale entry is a silent miscompile, so both trees go
//! in: every `src/**/*.rs` of this crate and of `vendor/regalloc2`, their
//! manifests and build scripts.

use std::hash::{Hash, Hasher};
use std::path::Path;

fn hash_file(h: &mut impl Hasher, path: &Path) {
    if !path.is_file() {
        return;
    }
    path.to_string_lossy().hash(h);
    std::fs::read(path)
        .unwrap_or_else(|e| panic!("build.rs: read {}: {e}", path.display()))
        .hash(h);
    println!("cargo:rerun-if-changed={}", path.display());
}

fn hash_tree(h: &mut impl Hasher, dir: &Path) {
    let mut ents: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("build.rs: read_dir {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    ents.sort();
    println!("cargo:rerun-if-changed={}", dir.display());
    for p in ents {
        if p.is_dir() {
            hash_tree(h, &p);
        } else if p.extension().is_some_and(|x| x == "rs" || x == "isle") {
            hash_file(h, &p);
        }
    }
}

fn main() {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for root in [".", "../vendor/regalloc2"] {
        let r = Path::new(root);
        hash_tree(&mut h, &r.join("src"));
        hash_file(&mut h, &r.join("Cargo.toml"));
        hash_file(&mut h, &r.join("build.rs"));
    }
    hash_file(&mut h, Path::new("../Cargo.lock"));
    println!("cargo:rustc-env=PLIRON_LOWER_BUILD_ID={:016x}", h.finish());
}
