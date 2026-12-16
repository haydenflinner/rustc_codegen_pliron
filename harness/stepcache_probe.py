#!/usr/bin/env python3
"""stepcache disk-tier health probe — measures hit rates, byte-identity,
prime cost, and cache growth on a leaf-N crate and (optionally) a bigger one.

Usage: python stepcache_probe.py --repo C:\\Users\\haydu\\code\\rustc_codegen_pliron [--n 4000] [--captest]

Phases (leaf crate, -O -Ccodegen-units=1):
  prime   — cold cache compile: expect all misses, establishes prime cost
  warm    — identical recompile: expect ~all pipe hits, byte-identical obj
  comment — comment-edit recompile: expect hits again (canonical keys)
  edit1   — one-fn body edit: expect N-1 hits / 1 miss, byte-identity vs uncached
  size    — cache dir size + file count

With --captest: exercise eviction. Set PLIRON_STEPCACHE_MB to a small cap,
re-prime fresh cache, verify total size stays bounded and warm hits still land.
"""
import argparse, os, re, shutil, subprocess, sys, time

def sh(cmd, env=None, cwd=None):
    e = dict(os.environ)
    if env:
        e.update(env)
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True, env=e, cwd=cwd)
    return r

def gen_leaf(path, n, seed=7):
    import random
    rng = random.Random(seed)
    fns = []
    for i in range(n):
        a, b, k = rng.getrandbits(32), rng.getrandbits(32), rng.randrange(1, 32)
        body = f"x.wrapping_mul(0x{a:08x}).rotate_right({k}) ^ 0x{b:08x}"
        if i and rng.random() < 0.25:
            body = f"({body}).wrapping_add(f{i - 1:05}(x))"
        fns.append(f"#[inline(never)]\npub fn f{i:05}(x: u64) -> u64 {{ {body} }}")
    stmts = " ".join(f"s = s.wrapping_add(f{i:05}(x));" for i in range(n))
    with open(path, "w") as f:
        f.write(f"""use std::sync::atomic::{{AtomicU64, Ordering}};
pub static COUNTER: AtomicU64 = AtomicU64::new(0);
pub static PLAIN: u64 = 7;
{chr(10).join(fns)}
pub fn probe(_x: u64) -> u64 {{
    // HOT_EDIT marker: the harness rewrites this body.
    0
}}
pub fn total(x: u64) -> u64 {{ let mut s = 0u64; {stmts} s }}
""")

def edit_probe(path, body):
    src = open(path).read()
    pat = re.compile(
        r"(pub fn probe\(_x: u64\) -> u64 \{\n"
        r"    // HOT_EDIT marker: the harness rewrites this body\.\n)"
        r"[^\n]*\n(\})"
    )
    new, n = pat.subn(lambda m: m.group(1) + "    " + body + "\n" + m.group(2), src)
    assert n == 1, f"probe marker matched {n}x"
    open(path, "w").write(new)

def counts(tracefile):
    txt = open(tracefile, errors="replace").read() if os.path.exists(tracefile) else ""
    rows = {}
    for line in txt.splitlines():
        m = re.search(r"stepcache (\S+)", line)
        if m:
            rows[m.group(1)] = rows.get(m.group(1), 0) + 1
    return rows

def compile_leaf(repo, src, out, cache, trace, extra_env=None, jobs_cgu=1):
    dll = os.path.join(repo, "target", "release", "rustc_codegen_pliron.dll")
    env = {
        "PLIRON_STEPCACHE": "1",
        "PLIRON_CACHE_DIR": cache,
        "PLIRON_CACHE_LOG": "1",
        "RUSTC_ICE": "0",
    }
    if extra_env:
        env.update(extra_env)
    for f in (trace,):
        if os.path.exists(f):
            os.unlink(f)
    t0 = time.time()
    r = sh(
        f'rustc -O -Ccodegen-units={jobs_cgu} --edition 2021 --crate-type rlib --emit obj '
        f'-Zcodegen-backend={dll} "{src}" --crate-name leafcachetest -o "{out}"',
        env=env,
        cwd=repo,
    )
    dt = time.time() - t0
    if r.returncode != 0:
        print("COMPILE FAILED:", r.stderr[-2000:])
        sys.exit(1)
    rows = {}
    for line in r.stderr.splitlines():
        m = re.search(r"stepcache (\S+)", line)
        if m:
            rows[m.group(1)] = rows.get(m.group(1), 0) + 1
    return dt, rows

def dir_stats(d):
    total, nfiles = 0, 0
    for root, _, files in os.walk(d):
        for f in files:
            nfiles += 1
            total += os.path.getsize(os.path.join(root, f))
    return total, nfiles

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--n", type=int, default=2000)
    ap.add_argument("--captest", action="store_true")
    ap.add_argument("--work", default=None)
    a = ap.parse_args()

    work = a.work or os.path.join(os.environ.get("TEMP", "/tmp"), "stepcache-probe")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    cache = os.path.join(work, "cache")
    src = os.path.join(work, "leaf.rs")
    trace = os.path.join(work, "trace.log")

    print(f"[setup] generating leaf-{a.n} crate in {work}")
    gen_leaf(src, a.n)

    # --- prime (cold) ---
    dt, c = compile_leaf(a.repo, src, os.path.join(work, "cold.obj"), cache, trace)
    miss = sum(v for k, v in c.items() if "miss" in k)
    hit = sum(v for k, v in c.items() if "hit" in k)
    print(f"[prime] {dt:.2f}s  hits={hit} misses={miss}  rows={c}")

    # --- warm identical recompile ---
    dt2, c2 = compile_leaf(a.repo, src, os.path.join(work, "warm.obj"), cache, trace)
    miss2 = sum(v for k, v in c2.items() if "miss" in k)
    hit2 = sum(v for k, v in c2.items() if "hit" in k)
    print(f"[warm ] {dt2:.2f}s  hits={hit2} misses={miss2}  rows={c2}")

    # byte-identity cold vs warm objects? rlib contains metadata+mtime-independent
    # object; compare the objects by size + hash
    for pair in [("cold.obj", "warm.obj")]:
        b1 = open(os.path.join(work, pair[0]), "rb").read()
        b2 = open(os.path.join(work, pair[1]), "rb").read()
        print(f"[bytes] {pair[0]} vs {pair[1]}: {'IDENTICAL' if b1 == b2 else 'DIFFER (len %d vs %d)' % (len(b1), len(b2))}")

    # --- comment edit ---
    with open(src, "a") as f:
        f.write("\n// a comment edit\n")
    dt3, c3 = compile_leaf(a.repo, src, os.path.join(work, "comment.obj"), cache, trace)
    miss3 = sum(v for k, v in c3.items() if "miss" in k)
    hit3 = sum(v for k, v in c3.items() if "hit" in k)
    print(f"[comment] {dt3:.2f}s  hits={hit3} misses={miss3}")

    # --- one body edit, fact-neutral (pure arithmetic) ---
    edit_probe(src, "1000 + _x")
    dt4, c4 = compile_leaf(a.repo, src, os.path.join(work, "edit1.obj"), cache, trace)
    miss4 = sum(v for k, v in c4.items() if "miss" in k)
    hit4 = sum(v for k, v in c4.items() if "hit" in k)
    print(f"[edit1] {dt4:.2f}s  hits={hit4} misses={miss4}  (want hits ~= N, misses small)")

    # byte-identity of edit1 vs an uncached compile of same source
    dt5, _ = compile_leaf(a.repo, src, os.path.join(work, "edit1-uncached.obj"),
                          os.path.join(work, "cache-empty"), trace)
    b1 = open(os.path.join(work, "edit1.obj"), "rb").read()
    b2 = open(os.path.join(work, "edit1-uncached.obj"), "rb").read()
    print(f"[bytes] edit1 cached vs uncached: {'IDENTICAL' if b1 == b2 else 'DIFFER'}")

    # --- fact-changing edit: atomic load alters probe's IPO facts ---
    edit_probe(src, "1000 + COUNTER.load(Ordering::Relaxed) as u64")
    dtf, cf = compile_leaf(a.repo, src, os.path.join(work, "editfact.obj"), cache, trace)
    hitf = sum(v for k, v in cf.items() if "hit" in k)
    missf = sum(v for k, v in cf.items() if "miss" in k)
    print(f"[editfact] {dtf:.2f}s  hits={hitf} misses={missf}  (COUNTER.load edit)")

    # byte-identity of the atomic edit too: cached vs uncached compile
    dtu, _ = compile_leaf(a.repo, src, os.path.join(work, "editfact-uncached.obj"),
                          os.path.join(work, "cache-empty2"), trace)
    bf1 = open(os.path.join(work, "editfact.obj"), "rb").read()
    bf2 = open(os.path.join(work, "editfact-uncached.obj"), "rb").read()
    print(f"[bytes] editfact cached vs uncached: {'IDENTICAL' if bf1 == bf2 else 'DIFFER — POSITIONAL REMAP SUSPECT'}")

    # --- plain static read (non-atomic memory reference) ---
    edit_probe(src, "1000 + PLAIN")
    dtp, cp = compile_leaf(a.repo, src, os.path.join(work, "editplain.obj"), cache, trace)
    hitp = sum(v for k, v in cp.items() if "hit" in k)
    missp = sum(v for k, v in cp.items() if "miss" in k)
    print(f"[editplain] {dtp:.2f}s  hits={hitp} misses={missp}  (PLAIN static read)")

    total, nfiles = dir_stats(cache)
    print(f"[size] cache dir: {total/1e6:.1f} MB in {nfiles} files")

    if a.captest:
        print("\n=== eviction cap test ===")
        # Distinct-seed compiles write disjoint key sets; without eviction
        # the cache grows linearly in the number of rounds. Cap sized at
        # ~2.5x one round's footprint: steady state must stay bounded.
        cache2 = os.path.join(work, "cache-cap")
        cap_mb = 10
        env = {"PLIRON_STEPCACHE_MB": str(cap_mb)}
        rounds = 10
        sizes = []
        for rnd in range(rounds):
            gen_leaf(src, a.n, seed=100 + rnd)
            # force-scan: drop the rate-limit marker so every round scans
            marker = os.path.join(cache2, ".evictscan")
            if os.path.exists(marker):
                os.unlink(marker)
            dt_r, c_r = compile_leaf(a.repo, src, os.path.join(work, f"cap{rnd}.obj"),
                                     cache2, trace, extra_env=env)
            t_r, nf_r = dir_stats(cache2) if os.path.exists(cache2) else (0, 0)
            hitr = sum(v for k, v in c_r.items() if "hit" in k)
            missr = sum(v for k, v in c_r.items() if "miss" in k)
            ev = {k: v for k, v in c_r.items() if "evict" in k}
            if ev:
                print(f"  evict rows: {ev}")
            sizes.append(t_r / 1048576)
            print(f"[cap-r{rnd}] {dt_r:.2f}s hits={hitr} misses={missr} cache={t_r/1048576:.1f}MiB files={nf_r}")
        # eviction log rows?
        growth = sizes[-1] / max(sizes[0], 0.1)
        print(f"[cap-verdict] sizes={[round(s,1) for s in sizes]} "
              f"{'BOUNDED' if sizes[-1] < cap_mb * 2 else 'UNBOUNDED'} (cap {cap_mb}MiB)")
        # warm recompile of the last round: hits should mostly survive
        # (its entries are the youngest in LRU order)
        dt_w, c_w = compile_leaf(a.repo, src, os.path.join(work, "capw.obj"), cache2, trace, extra_env=env)
        hitw = sum(v for k, v in c_w.items() if "hit" in k)
        missw = sum(v for k, v in c_w.items() if "miss" in k)
        print(f"[cap-warm] {dt_w:.2f}s hits={hitw} misses={missw}")

if __name__ == "__main__":
    main()
