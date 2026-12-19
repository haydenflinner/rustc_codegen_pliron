#!/usr/bin/env -S python3 -I
"""Interleaved runner for bench/appbench-ext (exact instructions + cycles + wall).

Covers runtime shapes absent from the 8 sightglass held-out programs:
  lz4_roundtrip   compression ratio-sensitive (lz4_flex 0.14.2)
  fft_f64         floating-point heavy mixed-radix FFT (rustfft 6.4.1)
  petgraph_alloc  allocation / pointer-chasing / drop churn (petgraph 0.8.3)
  bigint_modpow   wide-integer arithmetic + BigUint allocs (num-bigint 0.5.1)
  chacha_arx      portable branchless SIMD-shaped ARX quarter rounds

Usage:
  bench/appbench-ext/run.py [--rounds N] [--dylib PATH] [--only a,b] [--perf PATH]
                            [--offline] [--clean] [--json OUT]

Uses `perf stat` on Linux (big-vps) and `/usr/bin/time -l` on macOS.
All checksums are cross-checked between LLVM and pliron; any mismatch exits 1.
"""
import argparse, json, math, os, re, shutil, statistics, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import backend_path

WORKLOADS = ["lz4_roundtrip", "fft_f64", "petgraph_alloc", "bigint_modpow", "chacha_arx"]
EXPECTED = {
    "lz4_roundtrip": "6099200",
    "fft_f64": "363713",
    "petgraph_alloc": "9618738",
    "bigint_modpow": "10290637671341670279",
    "chacha_arx": "859654891168374",
}
SO = {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")
LIB = "" if sys.platform == "win32" else "lib"


def run_one(exe, wl, perf_bin):
    if sys.platform == "darwin":
        p = subprocess.run(["/usr/bin/time", "-l", exe, wl], capture_output=True, text=True, check=True)
        parts = p.stdout.strip().split()
        ins = re.search(r"(\d+)\s+instructions retired", p.stderr)
        cyc = re.search(r"(\d+)\s+cycles elapsed", p.stderr)
        return parts[1], float(parts[2]), (int(ins.group(1)) if ins else None), (int(cyc.group(1)) if cyc else None)
    perf = perf_bin or shutil.which("perf")
    if not perf:
        t0 = time.time()
        p = subprocess.run([exe, wl], capture_output=True, text=True, check=True)
        parts = p.stdout.strip().split()
        return parts[1], float(parts[2]), None, None
    p = subprocess.run([perf, "stat", "-e", "cycles,instructions", exe, wl],
                       capture_output=True, text=True, check=True)
    parts = p.stdout.strip().split()
    vals = {}
    for line in p.stderr.splitlines():
        m = re.match(r"\s*([0-9,]+)\s+(\S+)", line)
        if m and m.group(2) in ("cycles", "instructions"):
            vals[m.group(2)] = int(m.group(1).replace(",", ""))
    return parts[1], float(parts[2]), vals.get("instructions"), vals.get("cycles")


def geomean(xs):
    xs = [x for x in xs if x and x > 0]
    return math.exp(sum(map(math.log, xs)) / len(xs)) if xs else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--dylib", default=os.path.join(ROOT, f"target/release/{LIB}rustc_codegen_pliron.{SO}"))
    ap.add_argument("--only", default="")
    ap.add_argument("--perf", default="")
    ap.add_argument("--offline", action="store_true")
    ap.add_argument("--clean", action="store_true", help="remove build temp dir after running")
    ap.add_argument("--json", default="")
    a = ap.parse_args()
    wls = [w for w in WORKLOADS if not a.only or w in a.only.split(",")]
    lib = os.path.abspath(a.dylib)
    if not os.path.isfile(lib):
        sys.exit(f"no backend dylib at {lib}")
    keyed = backend_path.backend_path(lib)
    tmp_ctx = tempfile.TemporaryDirectory(prefix="appbench-ext-") if a.clean else None
    troot = tmp_ctx.name if tmp_ctx else os.path.join(ROOT, "target", "appbench-ext")
    try:
        base_env = dict(os.environ, CARGO_INCREMENTAL="0", RUSTC_WRAPPER="")
        if shutil.which("rustup"):
            tc = open(os.path.join(ROOT, "rust-toolchain.toml")).read().split('channel = "')[1].split('"')[0]
            base_env["RUSTUP_TOOLCHAIN"] = tc
        sides = {
            "llvm": dict(base_env),
            "pliron": dict(base_env, RUSTFLAGS=f"-Zcodegen-backend={keyed.replace(os.sep, '/')}"),
        }
        exes, build_s = {}, {}
        for side, env in sides.items():
            tdir = os.path.join(troot, side)
            cmd = ["cargo", "build", "--release", "--target-dir", tdir] + (["--offline"] if a.offline else [])
            t0 = time.time()
            r = subprocess.run(cmd, cwd=HERE, env=env, capture_output=True, text=True)
            build_s[side] = time.time() - t0
            if r.returncode != 0:
                sys.exit(f"{side} build failed:\n{r.stderr[-800:]}")
            exes[side] = os.path.join(tdir, "release", "appbench-ext.exe" if sys.platform == "win32" else "appbench-ext")
            print(f"built {side:6} in {build_s[side]:.1f}s", flush=True)

        data = {w: {s: {"chk": None, "ms": [], "ins": [], "cyc": []} for s in sides} for w in wls}
        for r in range(a.rounds):
            order = ["llvm", "pliron"] if r % 2 == 0 else ["pliron", "llvm"]
            for w in wls:
                for s in order:
                    chk, ms, ins, cyc = run_one(exes[s], w, a.perf)
                    d = data[w][s]
                    if d["chk"] is None:
                        d["chk"] = chk
                    elif d["chk"] != chk:
                        sys.exit(f"unstable checksum {w} {s}: {d['chk']} vs {chk}")
                    d["ms"].append(ms)
                    if ins is not None:
                        d["ins"].append(ins)
                    if cyc is not None:
                        d["cyc"].append(cyc)

        print(f"\n{'workload':<16} {'L_ms':>7} {'P_ms':>7} {'wall':>7} {'ins':>7} {'cyc':>7}  chk")
        rows, bad = [], False
        for w in wls:
            ld, pd = data[w]["llvm"], data[w]["pliron"]
            lm, pm = statistics.median(ld["ms"]), statistics.median(pd["ms"])
            wr = pm / lm
            ir = (statistics.median(pd["ins"]) / statistics.median(ld["ins"])) if ld["ins"] and pd["ins"] else None
            cr = (statistics.median(pd["cyc"]) / statistics.median(ld["cyc"])) if ld["cyc"] and pd["cyc"] else None
            ok = ld["chk"] == pd["chk"] == EXPECTED.get(w, ld["chk"])
            if not ok:
                bad = True
            rows.append({
                "workload": w, "llvm_ms": lm, "pliron_ms": pm, "wall_ratio": wr,
                "ins_ratio": ir, "cyc_ratio": cr, "llvm_chk": ld["chk"], "pliron_chk": pd["chk"], "ok": ok,
            })
            f = lambda x: f"{x:6.3f}x" if x else "      -"
            print(f"{w:<16} {lm:7.2f} {pm:7.2f} {f(wr)} {f(ir)} {f(cr)}  {'OK' if ok else 'MISMATCH'}")
        gm = {
            "wall": geomean([r["wall_ratio"] for r in rows]),
            "ins": geomean([r["ins_ratio"] for r in rows]),
            "cyc": geomean([r["cyc_ratio"] for r in rows]),
        }
        print(f"GEOMEAN ({len(rows)}): wall {gm['wall']:.3f}x  "
              + (f"ins {gm['ins']:.3f}x  " if gm["ins"] else "")
              + (f"cyc {gm['cyc']:.3f}x" if gm["cyc"] else ""))
        if a.json:
            os.makedirs(os.path.dirname(os.path.abspath(a.json)), exist_ok=True)
            json.dump({"rounds": a.rounds, "build_s": build_s, "geomean": gm, "rows": rows, "when": int(time.time())},
                      open(a.json, "w"), indent=1)
        sys.exit(1 if bad else 0)
    finally:
        if tmp_ctx:
            tmp_ctx.cleanup()


if __name__ == "__main__":
    main()
