#!/usr/bin/env python3
"""memprobe.py CRATES VARIANTS [--runs N] [--json OUT]

Peak RSS (wait4) of ctime.py inputs under variants:
  L          stock rustc (LLVM)
  P          pliron default
  Lmeta      stock, --emit=metadata (frontend floor, no codegen)
  Pmeta      pliron dylib loaded, --emit=metadata
  NAME:K=V+K2=V2   variant with env (separator `+`: jemalloc conf has commas);
                   NAME starting with P uses the pliron dylib, else stock

DYLIB=<path> overrides target/release/librustc_codegen_pliron.dylib.
Inject harness/heapprof libraries with DYLD_INSERT_LIBRARIES=... as a variant env.
"""
import json, os, shutil, statistics, sys, tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import ctime  # noqa: E402

DYLIB = os.environ.get("DYLIB", os.path.join(ROOT, "target/release/librustc_codegen_pliron.dylib"))


def strip_emit(args):
    out, skip = [], False
    for a in args:
        if skip:
            skip = False
            continue
        if a == "--emit":
            skip = True
            continue
        if a.startswith("--emit="):
            continue
        out.append(a)
    return out


def variant(args, v):
    name, _, envs = v.partition(":")
    env = {}
    for kv in filter(None, envs.split("+")):
        k, _, val = kv.partition("=")
        env[k] = val
    base = name.rstrip("meta") if name.endswith("meta") else name
    a = list(args)
    if name.endswith("meta"):
        a = strip_emit(a) + ["--emit=metadata"]
    backend = DYLIB if base.startswith("P") else None
    return a, backend, env


def main():
    crates = sys.argv[1].split(",")
    variants = sys.argv[2].split(";")
    runs = 1
    out = None
    rest = sys.argv[3:]
    while rest:
        if rest[0] == "--runs":
            runs = int(rest[1]); rest = rest[2:]
        elif rest[0] == "--json":
            out = rest[1]; rest = rest[2:]
        else:
            sys.exit("bad arg " + rest[0])
    ins = ctime.inputs()
    res = {}
    for r in range(runs):
        for c in crates:
            for v in variants:
                a, be, env = variant(ins[c], v)
                env = dict(ctime._INPUT_ENV.get(c) or {}, **env)
                tmp = tempfile.mkdtemp(prefix="memprobe")
                try:
                    dt, rss, size, err = ctime.time_one(a, be, tmp, xenv=env)
                finally:
                    shutil.rmtree(tmp, ignore_errors=True)
                if rss is None:
                    print(f"FAIL {c} {v}: {err}", file=sys.stderr)
                    continue
                res.setdefault(c, {}).setdefault(v, []).append((rss / 2**20, dt))
                print(f"{c:15s} {v:40s} {rss/2**20:8.1f} MiB {dt:6.2f}s", flush=True)
    print()
    for c in crates:
        line = [f"{c:15s}"]
        for v in variants:
            xs = [x[0] for x in res.get(c, {}).get(v, [])]
            line.append(f"{v}={statistics.median(xs):.1f}" if xs else f"{v}=NA")
        print("  ".join(line))
    if out:
        json.dump(res, open(out, "w"), indent=1)


main()
