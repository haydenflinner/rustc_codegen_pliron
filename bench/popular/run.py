#!/usr/bin/env -S python3 -I
"""Runtime of popular crates under pliron against stock rustc (LLVM).

  bench/popular/run.py [CRATE..] [--rounds N] [--side NAME:K=V,..]
                       [--dylib PATH] [--json OUT]

Each `bench/popular/<crate>/` is a small driver crate that pins one
library and runs a deterministic CPU-bound workload: `<bin> ITERS` prints
`chk <checksum> ns <timed ns>`. Inputs are generated in-process from fixed
seeds (no filesystem, no network): this measures codegen, not IO.

Sides: `llvm` (stock), `pliron` (this backend, defaults) and any
`--side NAME:K=V,..` (the backend with extra `PLIRON_*` environment). Each
pliron side builds through `harness/backend_path.py`'s keyed copy of the
release dylib, so cargo rebuilds exactly when the dylib or a knob changed.
Builds go to `target/popular/<crate>/<side>`.

Measurement, per round (sides interleaved, order flipped every round):
each binary runs at ITERS and at 2*ITERS under `/usr/bin/time -l`;
instructions and cycles per iteration are `(X(2N) - X(N)) / N`, which
cancels process startup and input generation (the method of
`harness/placement.py kernels`). Instructions are the primary number.
On a loaded machine macOS charges a process 0.1-0.3% of kernel work that
varies run to run and only ever adds, so the primary estimate is
`(min X(2N) - min X(N)) / N` over the rounds (`instr M`); the median of
the per-round differences is printed next to it (`med`) as a check.
Cycles and the timed wall clock follow placement and load and are
secondary. Every side's checksum
must equal llvm's at the same ITERS, or the run fails.
"""
import argparse, json, math, os, re, shutil, statistics, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import backend_path  # noqa: E402

# name -> (binary, ITERS, run environment). ITERS is sized so one
# iteration is 20-100 ms with LLVM.
CRATES = {
    "ripgrep": ("popular-ripgrep", 4, {}),
    # One worker: see the driver's header. POPULAR_THREADS=N for wall time.
    "rayon": ("popular-rayon", 8, {"POPULAR_THREADS": "1"}),
    "sha2": ("popular-sha2", 100, {}),
    "httparse": ("popular-httparse", 10, {}),
    "csv": ("popular-csv", 4, {}),
    "blake3": ("popular-blake3", 16, {}),
    "zstd": ("popular-zstd", 4, {}),
    "image": ("popular-image", 8, {}),
    "arrow": ("popular-arrow", 8, {}),
    "tokio": ("popular-tokio", 8, {}),
}
SO = {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")
LIB = "" if sys.platform == "win32" else "lib"
OUT = os.path.join(ROOT, "target", "popular")


def toolchain():
    t = open(os.path.join(ROOT, "rust-toolchain.toml")).read()
    return t.split('channel = "')[1].split('"')[0]


def side_env(side, dylib):
    name, _, arg = side.partition(":")
    env = dict(os.environ, CARGO_INCREMENTAL="0", RUSTC_WRAPPER="", RUSTUP_TOOLCHAIN=toolchain(),
               CARGO_TERM_COLOR="never", RUSTC_ICE=os.path.join(ROOT, "target", "ices"))
    env.pop("RUSTFLAGS", None)
    for k in [k for k in env if k.startswith("PLIRON_")]:
        del env[k]
    if name == "llvm":
        return name, env
    for kv in filter(None, arg.split(",")):
        k, _, v = kv.partition("=")
        env[k] = v
    keyed = backend_path.backend_path(dylib, env=env)
    # Cargo parses RUSTFLAGS across platforms; forward slashes avoid backslash escapes on Windows.
    env["RUSTFLAGS"] = f"-Zcodegen-backend={keyed.replace(os.sep, '/')}"
    return name, env


def build(crate, side, dylib, keep_going=False):
    name, env = side_env(side, dylib)
    tdir = os.path.join(OUT, crate, name)
    t0 = time.time()
    for attempt in range(3):  # earlyoom kills under load show up as failed builds
        r = subprocess.run(["cargo", "build", "--release", "--target-dir", tdir],
                           cwd=os.path.join(HERE, crate), env=env, capture_output=True, text=True)
        if r.returncode == 0:
            break
        time.sleep(5)
    log = os.path.join(OUT, crate, f"build-{name}.log")
    os.makedirs(os.path.dirname(log), exist_ok=True)
    open(log, "w").write(r.stdout + r.stderr)
    if r.returncode != 0:
        msg = f"{crate}: {side} build failed (see {log}):\n{r.stderr[-800:]}"
        if keep_going:
            print(f"  FAILED {msg}", file=sys.stderr, flush=True)
            return None
        sys.exit(msg)
    binary = CRATES[crate][0]
    print(f"  built {crate}/{name} in {time.time() - t0:.0f}s", flush=True)
    return os.path.join(tdir, "release", binary + (".exe" if sys.platform == "win32" else ""))


_LINUX_PERF = None


def _has_linux_perf():
    global _LINUX_PERF
    if _LINUX_PERF is None:
        if not sys.platform.startswith("linux") or not shutil.which("perf"):
            _LINUX_PERF = False
        else:
            r = subprocess.run(
                ["perf", "stat", "-x,", "-e", "instructions:u,cycles:u", "--", "true"],
                capture_output=True, text=True,
            )
            ok_ins = any("instructions:u" in l and l.split(",")[0].isdigit() for l in r.stderr.splitlines())
            _LINUX_PERF = r.returncode == 0 and ok_ins
    return _LINUX_PERF


def once(exe, iters, renv):
    env = dict(os.environ, **renv)
    if sys.platform == "darwin":
        cmd = ["/usr/bin/time", "-l", exe, str(iters)]
    elif _has_linux_perf():
        cmd = ["perf", "stat", "-x,", "-e", "instructions:u,cycles:u", "--", exe, str(iters)]
    else:
        cmd = [exe, str(iters)]
    p = subprocess.run(cmd, capture_output=True, text=True, env=env)
    m = re.search(r"chk (\S+) ns (\d+)", p.stdout)
    if p.returncode != 0 or not m:
        sys.exit(f"{exe} {iters} failed (rc {p.returncode}):\n{p.stdout[-400:]}{p.stderr[-400:]}")
    ins_val, cyc_val = 0, 0
    if sys.platform == "darwin":
        ins = re.search(r"(\d+)\s+instructions retired", p.stderr)
        cyc = re.search(r"(\d+)\s+cycles elapsed", p.stderr)
        ins_val = int(ins.group(1)) if ins else 0
        cyc_val = int(cyc.group(1)) if cyc else 0
    elif _has_linux_perf():
        for line in p.stderr.splitlines():
            parts = line.split(",")
            if len(parts) >= 3 and parts[0].isdigit():
                if "instructions" in parts[2]:
                    ins_val = int(parts[0])
                elif "cycles" in parts[2]:
                    cyc_val = int(parts[0])
    return m.group(1), int(m.group(2)), ins_val, cyc_val


def measure(crate, exes, rounds):
    binary, n, renv = CRATES[crate]
    sides = list(exes)
    data = {s: {"ins": [], "cyc": [], "ns": [], "chk": {}, "raw": []} for s in sides}
    for r in range(rounds):
        for s in (sides if r % 2 == 0 else sides[::-1]):
            a = once(exes[s], n, renv)
            b = once(exes[s], 2 * n, renv)
            d = data[s]
            for it, res in ((n, a), (2 * n, b)):
                if d["chk"].setdefault(it, res[0]) != res[0]:
                    sys.exit(f"{crate}/{s}: checksum not deterministic at {it}: {d['chk'][it]} vs {res[0]}")
            d["raw"].append((a[2], b[2], a[3], b[3]))
            d["ins"].append((b[2] - a[2]) / n)
            d["cyc"].append((b[3] - a[3]) / n)
            d["ns"].append(b[1] / (2 * n))
    bad = [s for s in sides[1:] if data[s]["chk"] != data[sides[0]]["chk"]]
    return data, bad


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("crates", nargs="*")
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--side", action="append", default=[])
    ap.add_argument("--dylib", default=os.path.join(ROOT, "target", "release", f"{LIB}rustc_codegen_pliron.{SO}"))
    ap.add_argument("--json", default="")
    ap.add_argument("--keep-going", action="store_true", help="continue past build/run failures and record them in JSON")
    a = ap.parse_args()
    crates = a.crates or list(CRATES)
    for c in crates:
        if c not in CRATES:
            sys.exit(f"unknown crate {c}; known: {', '.join(CRATES)}")
    sides = ["llvm", "pliron"] + a.side
    out = {"when": int(time.time()), "platform": sys.platform, "rounds": a.rounds, "crates": {}}
    rows = []
    any_failed = False
    for c in crates:
        exes = {}
        failed_sides = []
        for s in sides:
            sname = s.partition(":")[0]
            exe = build(c, s, a.dylib, keep_going=a.keep_going)
            if exe is None:
                failed_sides.append(sname)
            else:
                exes[sname] = exe
        if failed_sides:
            any_failed = True
            out["crates"][c] = {"build_failed": failed_sides}
            continue
        data, bad = measure(c, exes, a.rounds)
        names = list(exes)
        n = CRATES[c][1]
        med = {s: {k: statistics.median(data[s][k]) for k in ("ins", "cyc", "ns")} for s in names}
        for s in names:
            r = data[s]["raw"]
            med[s]["ins_min"] = (min(x[1] for x in r) - min(x[0] for x in r)) / n
            med[s]["cyc_min"] = (min(x[3] for x in r) - min(x[2] for x in r)) / n
        spread = {s: (max(data[s]["ins"]) - min(data[s]["ins"])) / med[s]["ins"] if med[s]["ins"] else
                     (max(data[s]["ns"]) - min(data[s]["ns"])) / med[s]["ns"] if med[s]["ns"] else 0
                  for s in names}
        b = med["llvm"]
        has_pmu = b["ins_min"] > 0 and med["pliron"]["ins_min"] > 0
        has_cyc = b["cyc_min"] > 0 and med["pliron"]["cyc_min"] > 0
        print(f"\n{c}: {a.rounds} rounds, per iteration (ITERS={n}); ratios to llvm")
        if has_pmu:
            print(f"  {'side':<12} {'instr M':>9} {'x':>7} {'med x':>7} {'spread':>7}  {'cycles M':>9} {'x':>7}  {'ms':>8} {'x':>7}")
            for s in names:
                m = med[s]
                cx = f"{m['cyc_min'] / b['cyc_min']:7.4f}" if has_cyc else "      -"
                cm = f"{m['cyc_min'] / 1e6:9.2f}" if has_cyc else "        -"
                print(f"  {s:<12} {m['ins_min'] / 1e6:9.2f} {m['ins_min'] / b['ins_min']:7.4f} {m['ins'] / b['ins']:7.4f} "
                      f"{spread[s] * 100:6.2f}%  {cm} {cx}  "
                      f"{m['ns'] / 1e6:8.3f} {m['ns'] / b['ns']:7.4f}")
        else:
            print(f"  {'side':<12} {'ms':>10} {'x':>8} {'spread':>8}  (wall-only: PMU unavailable)")
            for s in names:
                m = med[s]
                print(f"  {s:<12} {m['ns'] / 1e6:10.3f} {m['ns'] / b['ns']:8.4f} {spread[s] * 100:7.2f}%")
        if bad:
            any_failed = True
            print(f"  CHECKSUM MISMATCH: {', '.join(bad)} differ from llvm: "
                  + "; ".join(f"{s} {data[s]['chk']}" for s in names))
        out["crates"][c] = {"pmu": has_pmu, "median": med, "spread": spread, "mismatch": bad,
                            "raw": {s: {k: data[s][k] for k in ("ins", "cyc", "ns", "raw")} for s in names}}
        rows.append((
            c,
            med["pliron"]["ins_min"] / b["ins_min"] if has_pmu else None,
            med["pliron"]["cyc_min"] / b["cyc_min"] if has_cyc else None,
            med["pliron"]["ns"] / b["ns"],
            bool(bad),
        ))
    g = lambda xs: math.exp(sum(map(math.log, xs)) / len(xs)) if xs else None
    ins_gm = g([r[1] for r in rows if r[1]])
    cyc_gm = g([r[2] for r in rows if r[2]])
    wall_gm = g([r[3] for r in rows if r[3]])
    out["geomean"] = {"ins": ins_gm, "cyc": cyc_gm, "wall": wall_gm, "count": len(rows)}
    if len(rows) > 1:
        parts = []
        if ins_gm:
            parts.append(f"instructions {ins_gm:.4f}x")
        if cyc_gm:
            parts.append(f"cycles {cyc_gm:.4f}x")
        if wall_gm:
            parts.append(f"wall {wall_gm:.4f}x")
        print(f"\ngeomean pliron/llvm over {len(rows)}: " + ", ".join(parts))
    path = a.json or os.path.join(OUT, "results.json")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    json.dump(out, open(path, "w"), indent=1)
    sys.exit(1 if (any_failed and not a.keep_going) else 0)


if __name__ == "__main__":
    main()
