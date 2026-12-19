//! Bake a content fingerprint into `PLIRON_BUILD_ID` so step-cache keys
//! invalidate on any change that can alter `pliron-clif-opt`'s
//! `CLIF_in -> CLIF_out` transform — a stale hit would be a silent
//! miscompile.
//!
//! Covers every crate in `pliron-clif-opt`'s direct and transitive path
//! dependency graph (`pliron-clif-opt`, `pliron-cfg`, `pliron-hack`,
//! `vendor/pliron`, `vendor/pliron/pliron-derive`,
//! `vendor/cranelift-codegen`, `vendor/cranelift-codegen-meta`,
//! `vendor/cranelift-assembler-x64`, `vendor/cranelift-assembler-x64-meta`,
//! `vendor/cranelift-interpreter`) — their `src/**/*.{rs,isle}`,
//! `Cargo.toml`, and `build.rs` — plus workspace `Cargo.toml`/`Cargo.lock`,
//! build profile/target env vars, and `rustc -vV`.
//!
//! `git rev-parse HEAD` is deliberately omitted: once the full transitive
//! source graph, manifests, build scripts, and toolchain version are
//! hashed, `HEAD` adds no soundness (it only wiped the cache on docs,
//! harness, tests, and upstream/downstream crates outside the
//! `CLIF_in -> CLIF_out` boundary: 121/200 commits on `origin/main`).

use std::hash::{Hash, Hasher};
use std::path::Path;

fn hash_file(h: &mut impl Hasher, path: &str) {
    let p = Path::new(path);
    if !p.is_file() {
        return;
    }
    path.hash(h);
    std::fs::read(p)
        .unwrap_or_else(|e| panic!("build.rs: read {path}: {e}"))
        .hash(h);
    println!("cargo:rerun-if-changed={path}");
}

fn hash_dir(h: &mut impl Hasher, dir: &str) {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("build.rs: read_dir {dir}: {e}"))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "rs" || x == "isle"))
        .collect();
    files.sort();
    for f in files {
        let s = f.to_string_lossy();
        s.hash(h);
        std::fs::read(&f)
            .unwrap_or_else(|e| panic!("build.rs: read {}: {e}", f.display()))
            .hash(h);
        println!("cargo:rerun-if-changed={}", f.display());
    }
}

/// `hash_dir` over every subdirectory too, in sorted order.
fn hash_tree(h: &mut impl Hasher, dir: &str) {
    let mut dirs: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("build.rs: read_dir {dir}: {e}"))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    hash_dir(h, dir);
    for d in dirs {
        hash_tree(h, d.to_str().expect("utf-8 path"));
    }
}

fn hash_crate(h: &mut impl Hasher, root: &str) {
    let src = format!("{root}/src");
    if Path::new(&src).is_dir() {
        hash_tree(h, &src);
    }
    hash_file(h, &format!("{root}/Cargo.toml"));
    hash_file(h, &format!("{root}/build.rs"));
}

// r[impl par.cache.key]
fn main() {
    let mut h = std::collections::hash_map::DefaultHasher::new();

    // Direct and transitive workspace/patched crates used by pliron-clif-opt.
    for krate in [
        ".",
        "../pliron-cfg",
        "../pliron-hack",
        "../vendor/pliron",
        "../vendor/pliron/pliron-derive",
        "../vendor/cranelift-codegen",
        "../vendor/cranelift-codegen-meta",
        "../vendor/cranelift-assembler-x64",
        "../vendor/cranelift-assembler-x64-meta",
        "../vendor/cranelift-interpreter",
    ] {
        hash_crate(&mut h, krate);
    }

    // Workspace dependency resolution, patches, and profile settings.
    hash_file(&mut h, "../Cargo.toml");
    hash_file(&mut h, "../Cargo.lock");

    // Compiler / profile / target settings that affect pliron-clif-opt itself.
    for var in [
        "PROFILE",
        "OPT_LEVEL",
        "DEBUG",
        "CARGO_CFG_TARGET_ARCH",
        "CARGO_CFG_TARGET_OS",
        "CARGO_CFG_TARGET_ENV",
    ] {
        var.hash(&mut h);
        std::env::var(var).ok().hash(&mut h);
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    if let Ok(o) = std::process::Command::new(rustc).arg("-vV").output() {
        o.stdout.hash(&mut h);
    }

    println!("cargo:rustc-env=PLIRON_BUILD_ID={:016x}", h.finish());
}
