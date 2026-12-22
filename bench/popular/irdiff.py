#!/usr/bin/env -S python3 -I
"""Exact instruction counts of a popular-crate driver, ours against LLVM's,
per function and per source line.

  bench/popular/irdiff.py CRATE [--iters K] [--sub] [--env K=V ...]
                          [--top N] [--fn SUBSTR] [--skip-build] [--tag T]

The `bench/heldout/irdiff.py` method on `bench/popular/<crate>`: both sides
build for `aarch64-unknown-linux-musl` with line tables and run under
callgrind in docker; every executed address is charged to its ELF symbol
and source line. `--iters K` runs the driver with K iterations (default
1: setup is counted too). `--sub` also runs it with 2K and reports
`counts(2K) - counts(K)`, so only the steady-state iterations remain
(twice the callgrind time). The run environment is the one `run.py` uses
for the crate.
"""
import argparse, collections, importlib.util, os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hir = load(os.path.join(ROOT, "bench", "heldout", "irdiff.py"), "heldout_irdiff")
prun = load(os.path.join(HERE, "run.py"), "popular_run")
TARGET = hir.TARGET
OUT = os.path.join(ROOT, "target", "popular")


def build(crate, side, backend, env_extra, skip, tag):
    name = side if side == "llvm" or not tag else f"{side}-{tag}"
    tdir = os.path.join(OUT, crate, f"ir-{name}")
    binary = prun.CRATES[crate][0]
    exe = os.path.join(tdir, TARGET, "release", binary)
    if skip and os.path.exists(exe):
        return exe
    env = dict(os.environ, RUSTUP_TOOLCHAIN=prun.toolchain(), RUSTC_WRAPPER="", CARGO_INCREMENTAL="0",
               CARGO_PROFILE_RELEASE_DEBUG="line-tables-only", CARGO_PROFILE_RELEASE_STRIP="none",
               RUSTC_ICE=os.path.join(ROOT, "target", "ices"))
    for k in [k for k in env if k.startswith("PLIRON_")]:
        del env[k]
    flags = hir.linker_flags()
    if side != "llvm":
        env.update(env_extra)
        import backend_path  # run.py put harness/ on the path
        flags = f"-Zcodegen-backend={backend_path.backend_path(backend, env=env)} {flags}"
    env["RUSTFLAGS"] = flags
    r = subprocess.run(["cargo", "build", "--release", "--target", TARGET, "--target-dir", tdir],
                       cwd=os.path.join(HERE, crate), env=env, capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(exe):
        log = os.path.join(OUT, crate, f"build-ir-{name}.log")
        open(log, "w").write(r.stdout + r.stderr)
        sys.exit(f"irdiff: {side} build of {crate} failed (see {log})")
    return exe


def callgrind(crate, exe, tag, iters):
    out_dir = os.path.join(OUT, crate, "ir-out")
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, f"{tag}.{iters}.icallgrind")
    if os.path.exists(out):
        if os.path.getmtime(out) > os.path.getmtime(exe) and os.path.getsize(out) > 0:
            return out
        os.remove(out)
    renv = prun.CRATES[crate][2]
    envs = sum((["-e", f"{k}={v}"] for k, v in renv.items()), [])
    cmd = ["docker", "run", "--rm", *envs, "-v", f"{os.path.dirname(exe)}:/exe:ro", "-v", f"{out_dir}:/out",
           hir.IMAGE, "sh", "-c",
           f"valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out "
           f"--dump-instr=yes --dump-line=yes --compress-strings=no --compress-pos=no "
           f"/exe/{os.path.basename(exe)} {iters} >/tmp/stdout 2>/tmp/vg.err; rc=$?; cat /tmp/stdout; "
           f"cp /tmp/cg.out /out/{os.path.basename(out)} || {{ tail -5 /tmp/vg.err >&2; exit 1; }}; exit $rc"]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(out):
        sys.exit(f"irdiff: callgrind run failed for {tag}:\n{r.stderr[-2000:]}")
    print(f"  {tag} x{iters}: {r.stdout.strip()}", flush=True)
    return out


def counts(crate, exe, tag, iters, sub):
    t, f, l, b = hir.parse(callgrind(crate, exe, tag, iters), exe)
    if not sub:
        return t, f, l
    t2, f2, l2, _ = hir.parse(callgrind(crate, exe, tag, 2 * iters), exe)
    f2.subtract(f)
    l2.subtract(l)
    return t2 - t, f2, l2


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("crate")
    ap.add_argument("--iters", type=int, default=1)
    ap.add_argument("--sub", action="store_true")
    ap.add_argument("--env", action="append", default=[])
    ap.add_argument("--top", type=int, default=25)
    ap.add_argument("--fn")
    ap.add_argument("--skip-build", action="store_true")
    ap.add_argument("--tag", default="")
    ap.add_argument("--backend", default=os.path.join(ROOT, "target", "release", hir.run.DYLIB))
    a = ap.parse_args()
    if a.crate not in prun.CRATES:
        sys.exit(f"irdiff: unknown crate {a.crate}")
    env = dict(kv.split("=", 1) for kv in a.env)
    hir.ensure_image()
    res = {}
    for side in ("llvm", "pliron"):
        exe = build(a.crate, side, a.backend, env, a.skip_build, a.tag)
        tag = side if side == "llvm" or not a.tag else f"{side}-{a.tag}"
        res[side] = counts(a.crate, exe, tag, a.iters, a.sub)
    (lt, lf, ll), (pt, pf, pl) = res["llvm"], res["pliron"]
    what = f"per {a.iters} iteration(s), setup excluded" if a.sub else f"{a.iters} iteration(s) + setup"
    print(f"{a.crate} ({what}): llvm {lt / 1e6:.2f}M  pliron {pt / 1e6:.2f}M  x{pt / lt:.4f}  ({(pt - lt) / 1e6:+.2f}M)")
    dm = hir.demangle(set(lf) | set(pf))
    lfn, pfn = collections.Counter(), collections.Counter()
    for k, v in lf.items():
        lfn[hir.norm_fn(dm.get(k, k))] += v
    for k, v in pf.items():
        pfn[hir.norm_fn(dm.get(k, k))] += v
    gap = pt - lt

    def table(title, lc, pc, fmt):
        print(f"\n{title}  (difference in instructions; % of the whole gap)")
        keys = sorted(set(lc) | set(pc), key=lambda k: pc[k] - lc[k], reverse=True)
        rows = keys[:a.top] + ["..."] + keys[-max(a.top // 3, 5):]
        for k in rows:
            if k == "...":
                print("      ...")
                continue
            d = pc[k] - lc[k]
            print(f"  {d:+11d} {100 * d / gap if gap else 0:+6.1f}%  {lc[k]:>11d} -> {pc[k]:>11d}  {fmt(k)}")

    if a.fn:
        lfn = collections.Counter({k: v for k, v in lfn.items() if a.fn in k})
        pfn = collections.Counter({k: v for k, v in pfn.items() if a.fn in k})
    table("functions, self", lfn, pfn, lambda k: hir.short(k))
    if not a.fn:
        ln = collections.Counter()
        pn = collections.Counter()
        for (f, n), v in ll.items():
            ln[(hir.short_path(f or "?"), n)] += v
        for (f, n), v in pl.items():
            pn[(hir.short_path(f or "?"), n)] += v
        table("source lines", ln, pn, lambda k: f"{k[0]}:{k[1]}")


if __name__ == "__main__":
    main()
