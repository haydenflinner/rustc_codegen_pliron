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
import argparse, json, math, os, re, statistics, subprocess, sys, time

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
    env["RUSTFLAGS"] = f"-Zcodegen-backend={keyed}"
    return name, env


def build(crate, side, dylib):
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
        sys.exit(f"{crate}: {side} build failed (see {log}):\n{r.stderr[-800:]}")
    binary = CRATES[crate][0]
    print(f"  built {crate}/{name} in {time.time() - t0:.0f}s", flush=True)
    return os.path.join(tdir, "release", binary + (".exe" if sys.platform == "win32" else ""))


def once(exe, iters, renv):
    p = subprocess.run(["/usr/bin/time", "-l", exe, str(iters)], capture_output=True, text=True,
                       env=dict(os.environ, **renv))
    m = re.search(r"chk (\S+) ns (\d+)", p.stdout)
    if p.returncode != 0 or not m:
        sys.exit(f"{exe} {iters} failed (rc {p.returncode}):\n{p.stdout[-400:]}{p.stderr[-400:]}")
    ins = re.search(r"(\d+)\s+instructions retired", p.stderr)
    cyc = re.search(r"(\d+)\s+cycles elapsed", p.stderr)
    return m.group(1), int(m.group(2)), int(ins.group(1)) if ins else 0, int(cyc.group(1)) if cyc else 0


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
    a = ap.parse_args()
    crates = a.crates or list(CRATES)
    for c in crates:
        if c not in CRATES:
            sys.exit(f"unknown crate {c}; known: {', '.join(CRATES)}")
    sides = ["llvm", "pliron"] + a.side
    out = {"when": int(time.time()), "rounds": a.rounds, "crates": {}}
    rows = []
    for c in crates:
        exes = {s.partition(":")[0]: build(c, s, a.dylib) for s in sides}
        data, bad = measure(c, exes, a.rounds)
        names = list(exes)
        n = CRATES[c][1]
        med = {s: {k: statistics.median(data[s][k]) for k in ("ins", "cyc", "ns")} for s in names}
        for s in names:
            r = data[s]["raw"]
            med[s]["ins_min"] = (min(x[1] for x in r) - min(x[0] for x in r)) / n
            med[s]["cyc_min"] = (min(x[3] for x in r) - min(x[2] for x in r)) / n
        spread = {s: (max(data[s]["ins"]) - min(data[s]["ins"])) / med[s]["ins"] if med[s]["ins"] else 0
                  for s in names}
        print(f"\n{c}: {a.rounds} rounds, per iteration (ITERS={n}); ratios to llvm")
        print(f"  {'side':<12} {'instr M':>9} {'x':>7} {'med x':>7} {'spread':>7}  {'cycles M':>9} {'x':>7}  {'ms':>8} {'x':>7}")
        b = med["llvm"]
        for s in names:
            m = med[s]
            print(f"  {s:<12} {m['ins_min'] / 1e6:9.2f} {m['ins_min'] / b['ins_min']:7.4f} {m['ins'] / b['ins']:7.4f} "
                  f"{spread[s] * 100:6.2f}%  {m['cyc_min'] / 1e6:9.2f} {m['cyc_min'] / b['cyc_min']:7.4f}  "
                  f"{m['ns'] / 1e6:8.3f} {m['ns'] / b['ns']:7.4f}")
        if bad:
            print(f"  CHECKSUM MISMATCH: {', '.join(bad)} differ from llvm: "
                  + "; ".join(f"{s} {data[s]['chk']}" for s in names))
        out["crates"][c] = {"median": med, "spread": spread, "mismatch": bad,
                            "raw": {s: {k: data[s][k] for k in ("ins", "cyc", "ns", "raw")} for s in names}}
        rows.append((c, med["pliron"]["ins_min"] / b["ins_min"], med["pliron"]["cyc_min"] / b["cyc_min"], bool(bad)))
    if len(rows) > 1:
        g = lambda xs: math.exp(sum(map(math.log, xs)) / len(xs))
        print(f"\ngeomean pliron/llvm over {len(rows)}: instructions {g([r[1] for r in rows]):.4f}x, "
              f"cycles {g([r[2] for r in rows]):.4f}x")
    path = a.json or os.path.join(OUT, "results.json")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    json.dump(out, open(path, "w"), indent=1)
    sys.exit(1 if any(r[3] for r in rows) else 0)


if __name__ == "__main__":
    main()
