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
import json, os, shutil, statistics, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import ctime  # noqa: E402

DYLIB = os.environ.get("DYLIB", os.path.join(ROOT, "target/release/librustc_codegen_pliron.dylib"))


def run_one(args, backend, tmp, xenv):
    """ctime.time_one's command, plus CPU time and minor faults from wait4."""
    cmd = [ctime.RUSTC, "-O", "--out-dir", tmp] + args
    if backend:
        cmd.append(f"-Zcodegen-backend={backend}")
    env = dict(os.environ, RUSTUP_TOOLCHAIN=ctime.TOOLCHAIN, RUSTC_ICE=os.path.join(ROOT, "target/ices"), **(xenv or {}))
    env.setdefault("PLIRON_CGUCACHE", "0")  # as ctime.time_one
    t = time.time()
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    err = p.stderr.read()
    _, status, ru = os.wait4(p.pid, 0)
    dt = time.time() - t
    code = os.waitstatus_to_exitcode(status)
    if code != 0:
        # A negative code is a signal: -15 is usually earlyoom on a loaded host.
        return None, f"exit {code}: " + err[-800:]
    rss = ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
    return dict(rss=rss / 2**20, wall=dt, cpu=ru.ru_utime + ru.ru_stime, sys=ru.ru_stime, minflt=ru.ru_minflt), ""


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
                    m, err = run_one(a, be, tmp, env)
                finally:
                    shutil.rmtree(tmp, ignore_errors=True)
                if m is None:
                    print(f"FAIL {c} {v}: {err}", file=sys.stderr)
                    continue
                res.setdefault(c, {}).setdefault(v, []).append(m)
                print(f"{c:15s} {v:40s} {m['rss']:8.1f} MiB {m['wall']:6.2f}s cpu {m['cpu']:6.2f}s sys {m['sys']:5.2f}s minflt {m['minflt']:8d}", flush=True)
    print()
    for c in crates:
        line = [f"{c:15s}"]  # medians: rss/wall/cpu(user+sys)/minor faults
        for v in variants:
            xs = res.get(c, {}).get(v, [])
            md = lambda k: statistics.median(x[k] for x in xs)
            line.append(f"{v}={md('rss'):.1f}MiB/{md('wall'):.2f}s/cpu{md('cpu'):.2f}s/flt{md('minflt')/1e3:.0f}k" if xs else f"{v}=NA")
        print("  ".join(line))
    if out:
        json.dump(res, open(out, "w"), indent=1)


main()
