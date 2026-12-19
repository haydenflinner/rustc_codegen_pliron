#!/usr/bin/env -S python3 -I
"""Capstone measurement runner: ctime-v3 (14 inputs) + bench/appbench-ext (5 workloads).

Produces a versioned, reproducible snapshot for one backend commit on macOS,
x86-64 Linux (big-vps), or Windows (x86-64 MSVC). Does NOT run unless invoked
without --dry-run.

Usage:
  harness/capstone.py [--dylib PATH] [--runs 3] [--rounds 5] [--out DIR]
                      [--per-input] [--llvm-cache PATH] [--perf PATH]
                      [--offline] [--with-frames] [--with-parity]
                      [--skip-ctime] [--skip-appbench] [--check-lock]
                      [--dry-run]
"""
import argparse, glob, json, math, os, platform, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SO = {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")
LIB = "" if sys.platform == "win32" else "lib"

V1_INPUTS = ["kernels", "kernels-wasm", "regex-syntax", "regex-wasm", "syn"]
V2_INPUTS = V1_INPUTS + ["aho-corasick", "regex-automata", "gimli"]
V3_INPUTS = V2_INPUTS + [
    "serde-derive", "serde-json", "miniz-oxide", "num-bigint", "unicode-norm", "futures-util",
]


def git_rev():
    p = subprocess.run(
        ["git", "-C", ROOT, "rev-parse", "--short=8", "HEAD"],
        capture_output=True, text=True,
    )
    return p.stdout.strip() if p.returncode == 0 else "unknown"


def find_perf(override):
    if override:
        return override
    p = shutil.which("perf")
    if p:
        return p
    if sys.platform.startswith("linux"):
        cands = sorted(glob.glob("/nix/store/*-perf-*/bin/perf"))
        if cands:
            return cands[-1]
    return ""


def geomean(xs):
    xs = [x for x in xs if x and x > 0]
    return math.exp(sum(map(math.log, xs)) / len(xs)) if xs else None


def rating(r):
    if not r or r <= 0:
        return None
    return max(0.0, min(150.0, 100.0 + 50.0 * math.log2(1.0 / r)))


def free_gb(path):
    st = shutil.disk_usage(path)
    return st.free / (1024 ** 3)


def check_lock(lock_path="/tmp/dsa-build.lock"):
    if not sys.platform.startswith("linux") or not os.path.exists(lock_path):
        return True, "no-lock"
    p = subprocess.run(["flock", "-n", lock_path, "true"], capture_output=True)
    if p.returncode == 0:
        return True, "free"
    holder = ""
    hp = lock_path + ".holder"
    if os.path.exists(hp):
        holder = open(hp).read().strip()
    return False, f"held ({holder})" if holder else "held"


def run_cmd(cmd, dry_run, env=None, label=""):
    printable = " ".join(cmd)
    if dry_run:
        print(f"[dry-run] {label + ': ' if label else ''}{printable}")
        return 0
    print(f"[run] {label + ': ' if label else ''}{printable}", flush=True)
    p = subprocess.run(cmd, cwd=ROOT, env=env)
    return p.returncode


def merge_ctime_parts(part_paths, out_path, rev, runs):
    by_name = {}
    for pp in part_paths:
        if not os.path.exists(pp):
            continue
        data = json.load(open(pp))
        for r in data.get("rows", []):
            by_name[r["input"]] = r
    rows = [by_name[n] for n in V3_INPUTS if n in by_name]

    def subset(names):
        rs = [by_name[n] for n in names if n in by_name]
        if not rs:
            return None
        return {
            "count": len(rs),
            "cmp": geomean([r.get("ratio") for r in rs]),
            "mem": geomean([r.get("rss_ratio") for r in rs]),
            "siz": geomean([r.get("size_ratio") for r in rs]),
        }

    subsets = {k: v for k, v in (("v1", subset(V1_INPUTS)), ("v2", subset(V2_INPUTS)), ("v3", subset(V3_INPUTS))) if v}
    v3 = subsets.get("v3", {})
    merged = {
        "schema": "ctime-v3",
        "rev": rev,
        "profile": "custom",
        "runs": runs,
        "interleaved": True,
        "llvm_only": False,
        "per_input_merged": True,
        "missing": [n for n in V3_INPUTS if n not in by_name],
        "geomean": {"cmp": v3.get("cmp"), "mem": v3.get("mem"), "siz": v3.get("siz")},
        "subset_geomeans": subsets,
        "rows": rows,
        "when": int(time.time()),
    }
    json.dump(merged, open(out_path, "w"), indent=1)
    return merged


def write_summary(out_dir, rev, plat, ct, ab):
    lines = [
        f"# Capstone measurement — `{rev}` ({plat})",
        "",
        f"Measured: {time.strftime('%Y-%m-%d %H:%M:%S UTC', time.gmtime())}",
        "",
    ]
    summary = {"rev": rev, "platform": plat, "when": int(time.time())}
    if ct:
        sg = ct.get("subset_geomeans", {})
        g = ct.get("geomean", {})
        summary["ctime_v3"] = {"count": len(ct.get("rows", [])), "missing": ct.get("missing", []), "geomean": g, "subset_geomeans": sg}
        lines += [
            "## Compile (`ctime-v3`, interleaved)",
            "",
            "| subset | n | CMP | MEM | SIZ | ratings (C/M/S) |",
            "|---|---:|---:|---:|---:|---|",
        ]
        for label in ("v1", "v2", "v3"):
            s = sg.get(label)
            if not s:
                continue
            rc, rm, rs = rating(s["cmp"]), rating(s["mem"]), rating(s["siz"])
            fmt_r = lambda x: f"{x:.0f}" if x is not None else "-"
            fmt_x = lambda x: f"{x:.3f}x" if x is not None else "-"
            cnt = s.get("count", {"v1": 5, "v2": 8, "v3": 14}.get(label, "-"))
            lines.append(
                f"| `{label}` | {cnt} | {fmt_x(s['cmp'])} | {fmt_x(s['mem'])} | {fmt_x(s['siz'])} | {fmt_r(rc)}/{fmt_r(rm)}/{fmt_r(rs)} |"
            )
        axes = [("CMP", g.get("cmp")), ("MEM", g.get("mem")), ("SIZ", g.get("siz"))]
        axes = [(k, rating(v)) for k, v in axes if v]
        if axes:
            w = min(axes, key=lambda kv: kv[1])
            lines.append(f"\nWorst `ctime-v3` axis: **{w[0]} ({w[1]:.0f})**")
        if ct.get("missing"):
            lines.append(f"\nMissing inputs: {', '.join(ct['missing'])}")
        lines.append("")

    if ab:
        g = ab.get("geomean", {})
        summary["appbench_ext"] = {"rounds": ab.get("rounds"), "geomean": g, "rows": ab.get("rows", [])}
        fx = lambda x: f"{x:.3f}x" if x else "-"
        lines += [
            f"## Runtime (`bench/appbench-ext`, {ab.get('rounds')} interleaved rounds)",
            "",
            f"GEOMEAN: **wall {fx(g.get('wall'))}** · ins {fx(g.get('ins'))} · cyc {fx(g.get('cyc'))}",
            "",
            "| workload | L ms | P ms | wall | ins | cyc | ok |",
            "|---|---:|---:|---:|---:|---:|---|",
        ]
        for r in ab.get("rows", []):
            lines.append(
                f"| `{r['workload']}` | {r['llvm_ms']:.2f} | {r['pliron_ms']:.2f} | "
                f"{fx(r.get('wall_ratio'))} | {fx(r.get('ins_ratio'))} | {fx(r.get('cyc_ratio'))} | "
                f"{'OK' if r.get('ok') else 'FAIL'} |"
            )
        lines.append("")

    json.dump(summary, open(os.path.join(out_dir, "summary.json"), "w"), indent=1)
    open(os.path.join(out_dir, "summary.md"), "w").write("\n".join(lines))
    print("\n".join(lines))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dylib", default=os.path.join(ROOT, f"target/release/{LIB}rustc_codegen_pliron.{SO}"))
    ap.add_argument("--runs", type=int, default=3, help="ctime-v3 interleaved rounds")
    ap.add_argument("--rounds", type=int, default=5, help="appbench-ext interleaved rounds")
    ap.add_argument("--out", default="")
    ap.add_argument("--per-input", action="store_true", help="run ctime-v3 one input at a time and merge (recommended on Windows)")
    ap.add_argument("--llvm-cache", default="", help="pass --llvm-cache PATH to ctime.py")
    ap.add_argument("--perf", default="", help="explicit perf binary path on Linux")
    ap.add_argument("--offline", action="store_true", help="pass --offline to appbench-ext/run.py")
    ap.add_argument("--with-frames", action="store_true", help="also run harness/frames.py")
    ap.add_argument("--with-parity", action="store_true", help="also run harness/parity.py")
    ap.add_argument("--skip-ctime", action="store_true")
    ap.add_argument("--skip-appbench", action="store_true")
    ap.add_argument("--check-lock", action="store_true", help="abort if /tmp/dsa-build.lock is held on Linux")
    ap.add_argument("--dry-run", action="store_true", help="validate environment and print commands without measuring")
    a = ap.parse_args()

    rev = git_rev()
    plat = f"{platform.machine()}-{sys.platform}"
    dylib = os.path.abspath(a.dylib)
    out_dir = os.path.abspath(a.out or os.path.join(ROOT, "target", "capstone", f"{rev}-{plat}"))
    perf = find_perf(a.perf)
    fg = free_gb(ROOT)
    lock_ok, lock_msg = check_lock()

    print(f"capstone: rev={rev} plat={plat} free={fg:.1f}GB lock={lock_msg}")
    print(f"  dylib: {dylib} ({'OK' if os.path.isfile(dylib) else 'MISSING'})")
    print(f"  out:   {out_dir}")
    if sys.platform.startswith("linux"):
        print(f"  perf:  {perf or 'MISSING (wall-clock only)'}")
    if not a.dry_run and not os.path.isfile(dylib):
        sys.exit(f"missing backend dylib: {dylib}")
    if a.check_lock and not lock_ok and not a.dry_run:
        sys.exit(f"/tmp/dsa-build.lock is {lock_msg}")
    if fg < 5.0 and not a.dry_run:
        sys.exit(f"only {fg:.1f} GB free (< 5 GB)")
    if not a.dry_run:
        os.makedirs(out_dir, exist_ok=True)

    py = [sys.executable, "-I"]
    ct_out = os.path.join(out_dir, "ctime-v3.json")
    ab_out = os.path.join(out_dir, "appbench-ext.json")
    rc_all = 0

    if not a.skip_ctime:
        cache_args = ["--llvm-cache", os.path.abspath(a.llvm_cache)] if a.llvm_cache else []
        if a.per_input:
            parts = []
            for n in V3_INPUTS:
                pp = os.path.join(out_dir, f"ct-{n}.json")
                parts.append(pp)
                cmd = py + [os.path.join(ROOT, "harness/ctime.py"), "--v3", "--runs", str(a.runs),
                            "--only", n, "--dylib", dylib, "--json", pp] + cache_args
                rc = run_cmd(cmd, a.dry_run, label=f"ctime:{n}")
                if rc != 0:
                    print(f"WARN: ctime {n} exited {rc}", flush=True)
                    rc_all = rc_all or rc
            if not a.dry_run:
                merge_ctime_parts(parts, ct_out, rev, a.runs)
        else:
            cmd = py + [os.path.join(ROOT, "harness/ctime.py"), "--v3", "--runs", str(a.runs),
                        "--dylib", dylib, "--json", ct_out] + cache_args
            rc = run_cmd(cmd, a.dry_run, label="ctime-v3")
            rc_all = rc_all or rc

    if not a.skip_appbench:
        cmd = py + [os.path.join(ROOT, "bench/appbench-ext/run.py"),
                    "--rounds", str(a.rounds), "--clean", "--dylib", dylib, "--json", ab_out]
        if perf:
            cmd += ["--perf", perf]
        if a.offline:
            cmd += ["--offline"]
        rc = run_cmd(cmd, a.dry_run, label="appbench-ext")
        rc_all = rc_all or rc

    if a.with_frames:
        rc = run_cmd(py + [os.path.join(ROOT, "harness/frames.py")], a.dry_run, label="frames")
        rc_all = rc_all or rc

    if a.with_parity:
        rc = run_cmd(py + [os.path.join(ROOT, "harness/parity.py")], a.dry_run, label="parity")
        rc_all = rc_all or rc

    if not a.dry_run:
        ct = json.load(open(ct_out)) if os.path.exists(ct_out) else None
        ab = json.load(open(ab_out)) if os.path.exists(ab_out) else None
        write_summary(out_dir, rev, plat, ct, ab)
    sys.exit(rc_all)


if __name__ == "__main__":
    main()
