#!/usr/bin/env python3
"""cacheident — multi-CGU byte-identity oracle for the stepcache disk tier.

The leaf-crate probe (stepcache_probe.py) compiles -Ccodegen-units=1, so it
structurally cannot exercise the failure class that matters most: shared
generic instantiations (Vec growth, RawVecInner::grow_amortized, ...) landing
in several CGUs of one crate, where cross-instantiation cache hits replay
one instantiation's compilation product into another's context.

This oracle:
  1. generates a crate whose many functions all use Vec<u64>/Vec<u8> growth
     paths (shared generics instantiate in many CGUs at -Ccodegen-units=16)
  2. compiles it uncached -> reference rlib
  3. compiles it with the disk pipe cache on -> test rlib
  4. extracts both rlibs' .rcgu.o members and compares byte-for-byte
  5. repeats --reps times (cross-CGU producer ordering is parallel; a
     race-dependent bug is intermittent)

Exit 0 = byte-identical everywhere. Exit 1 = mismatch (the miscompile
signature). Usage:
  python harness/cacheident.py --repo . [--reps 3] [--cgus 16] [--n 300]
"""
import argparse, glob, os, shutil, subprocess, sys, tempfile

def sh(cmd, env=None, cwd=None):
    e = dict(os.environ)
    if env:
        e.update(env)
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, env=e, cwd=cwd)

def gen_crate(path, n):
    fns = []
    for i in range(n):
        # distinct per-fn arithmetic so the functions themselves differ, but
        # every one of them drives the same shared Vec growth/instantiation
        # paths — those generics are what multi-CGU instantiation hits serve.
        fns.append(
            f"#[inline(never)]\npub fn f{i:04}(x: u64) -> u64 {{\n"
            f"    let mut v: Vec<u64> = Vec::new();\n"
            f"    for k in 0..(x % 7 + {i % 5 + 2}) {{ v.push(x ^ {i * 0x9e3779b97f4a7c15 & 0xffffffff}u64.wrapping_add(k)); }}\n"
            f"    let mut w: Vec<u8> = Vec::new();\n"
            f"    for k in 0..(x % 5 + 2) {{ w.push((x as u8).wrapping_add(k as u8)); }}\n"
            f"    v.iter().sum::<u64>() + w.len() as u64\n"
            f"}}"
        )
    uses = " ".join(f"s = s.wrapping_add(f{i:04}(x));" for i in range(n))
    with open(path, "w") as f:
        f.write("\n".join(fns) + f"\npub fn total(x: u64) -> u64 {{ let mut s = 0u64; {uses} s }}\n")

def build(repo, src, out, cache, env_extra, cgus):
    dll = None
    for cand in ("rustc_codegen_pliron.dll", "librustc_codegen_pliron.so", "librustc_codegen_pliron.dylib"):
        p = os.path.join(repo, "target", "release", cand)
        if os.path.exists(p):
            dll = p
            break
    assert dll, "no release backend dylib — cargo build --release first"
    env = {"RUSTC_ICE": "0", "RUSTC_BOOTSTRAP": "1"}
    env.update(env_extra)
    if cache:
        env["PLIRON_CACHE_DIR"] = cache
    r = sh(
        f'rustc -O -Ccodegen-units={cgus} --edition 2021 --crate-type rlib --crate-name cacheidenttest '
        f'-Zcodegen-backend={dll} "{src}" -o "{out}"',
        env=env, cwd=repo,
    )
    if r.returncode != 0:
        print("COMPILE FAILED:", r.stderr[-1500:])
        sys.exit(2)

def extract(ar, rlib, dest):
    shutil.rmtree(dest, ignore_errors=True)
    os.makedirs(dest)
    r = sh(f'"{ar}" x "{os.path.abspath(rlib)}"', cwd=dest)
    if r.returncode != 0:
        print("ar extract failed:", r.stderr[-500:])
        sys.exit(2)
    return sorted(glob.glob(os.path.join(dest, "*.rcgu.o")))

def llvm_ar(repo):
    r = sh("rustc --print sysroot")
    sysroot = r.stdout.strip()
    r2 = sh("rustc -vV")
    host = [l.split(":", 1)[1].strip() for l in r2.stdout.splitlines() if l.startswith("host:")][0]
    for cand in (os.path.join(sysroot, "lib", "rustlib", host, "bin", "llvm-ar"),
                 os.path.join(sysroot, "lib", "rustlib", host, "bin", "llvm-ar.exe")):
        if os.path.exists(cand):
            return cand
    return "llvm-ar"

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--cgus", type=int, default=16)
    ap.add_argument("--n", type=int, default=1000)
    ap.add_argument("--work", default=None)
    a = ap.parse_args()

    work = a.work or tempfile.mkdtemp(prefix="cacheident-")
    os.makedirs(work, exist_ok=True)
    src = os.path.join(work, "gen.rs")
    gen_crate(src, a.n)
    ar = llvm_ar(a.repo)
    print(f"[setup] crate n={a.n} cgus={a.cgus} work={work}")

    # uncached reference
    os.makedirs(os.path.join(work, "r"), exist_ok=True)
    ref_rlib = os.path.join(work, "r", "out.rlib")
    build(a.repo, src, ref_rlib, None,
          {"PLIRON_STEPCACHE": "0", "PLIRON_MEMCACHE": "0"}, a.cgus)
    ref_objs = extract(ar, ref_rlib, os.path.join(work, "refx"))
    print(f"[ref ] {len(ref_objs)} rcgu objects")
    if not ref_objs:
        print("FAIL: no rcgu objects in reference rlib")
        sys.exit(2)

    # Prime one shared cache first: a fresh-cache build's CGUs all compile
    # concurrently, so stores rarely land before the matching lookups —
    # hits almost never fire and the oracle is vacuous. Priming makes the
    # hit builds replay cross-process variants deterministically, which is
    # exactly the corruption shape this guards (the original bug was a hit
    # replaying a variant stored by another module/process).
    prime_cache = os.path.join(work, "primecache")
    os.makedirs(os.path.join(work, "prime"), exist_ok=True)
    prime_rlib = os.path.join(work, "prime", "out.rlib")
    build(a.repo, src, prime_rlib, prime_cache,
          {"PLIRON_STEPCACHE": "1", "PLIRON_MEMCACHE": "0"}, a.cgus)
    print("[prime] cache populated")

    bad = 0
    for rep in range(1, a.reps + 1):
        cache = prime_cache
        os.makedirs(os.path.join(work, f"t{rep}"), exist_ok=True)
        test_rlib = os.path.join(work, f"t{rep}", "out.rlib")
        # pipe-disk tier only — the corruption this oracle guards lived there;
        # mem tier is intra-process and was clean in every bisect arm.
        build(a.repo, src, test_rlib, cache,
              {"PLIRON_STEPCACHE": "1", "PLIRON_MEMCACHE": "0"}, a.cgus)
        test_objs = extract(ar, test_rlib, os.path.join(work, f"testx{rep}"))
        names_ref = {os.path.basename(f): f for f in ref_objs}
        ndiff, ncmp, missing = 0, 0, 0
        for tf in test_objs:
            b = os.path.basename(tf)
            rf = names_ref.get(b)
            if not rf:
                missing += 1
                continue
            ncmp += 1
            if open(tf, "rb").read() != open(rf, "rb").read():
                ndiff += 1
                if ndiff <= 3:
                    print(f"  DIFF rep{rep}: {b} (test {os.path.getsize(tf)}B vs ref {os.path.getsize(rf)}B)")
        status = "OK" if ndiff == 0 and missing == 0 else "MISMATCH"
        print(f"[rep{rep}] {status}: {ndiff}/{ncmp} differ, {missing} missing")
        if ndiff or missing:
            bad += 1
    print("cacheident:", "FAIL" if bad else "PASS", f"({bad}/{a.reps} reps mismatching)")
    sys.exit(1 if bad else 0)

if __name__ == "__main__":
    main()
