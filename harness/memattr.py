#!/usr/bin/env -S python3 -I
"""Memory-attribution runner for compile-time peak RSS across a standard knob matrix.

Answers "where does compile memory live?" in one command using harness/ctime.py's
cached inputs and exact RSS measurement (`wait4` on macOS/Linux,
`PeakWorkingSetSize` on Windows).

Usage:
  harness/memattr.py [--crates syn,regex-syntax,kernels]
                     [--matrix full|quick] [--runs 2] [--dylib PATH]
                     [--only-variants a,b] [--add NAME:K=V,... ...]
                     [--json OUT] [--md OUT] [--heap-cmd] [--dry-run]

Standard variants (`--matrix full`):
  stock           stock rustc (LLVM baseline)
  default         pliron default
  pipeline-empty  PLIRON_PIPELINE=
  inline-0        PLIRON_INLINE=0
  stepcache-0     PLIRON_STEPCACHE=0
  stepcache-1     PLIRON_STEPCACHE=1 (fresh temp cache dir)
  xfacts-0        PLIRON_XFACTS=0
  cgu-1..cgu-16   -C codegen-units={1,2,4,8,16}
"""
import argparse, json, os, shutil, statistics, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import ctime

MIB = 1024 * 1024
DEFAULT_CRATES = ["syn", "regex-syntax", "kernels"]
FULL_VARIANTS = [
    ("stock", [], {}, True),
    ("default", [], {}, False),
    ("pipeline-empty", [], {"PLIRON_PIPELINE": ""}, False),
    ("inline-0", [], {"PLIRON_INLINE": "0"}, False),
    ("stepcache-0", [], {"PLIRON_STEPCACHE": "0"}, False),
    ("stepcache-1", [], {"PLIRON_STEPCACHE": "1"}, False),
    ("xfacts-0", [], {"PLIRON_XFACTS": "0"}, False),
    ("cgu-1", ["-C", "codegen-units=1"], {}, False),
    ("cgu-2", ["-C", "codegen-units=2"], {}, False),
    ("cgu-4", ["-C", "codegen-units=4"], {}, False),
    ("cgu-8", ["-C", "codegen-units=8"], {}, False),
    ("cgu-16", ["-C", "codegen-units=16"], {}, False),
]
QUICK_NAMES = {"stock", "default", "pipeline-empty", "inline-0", "stepcache-0", "xfacts-0", "cgu-1"}

HEAP_NOTE = """
Allocation-stack profiling on big-vps x86-64 Linux (verified 2026-12-20):
  `heaptrack` is NOT installed in the big-vps Nix environment; `valgrind`
  3.27.1 (`massif` + `ms_print`) IS installed. Because `rustc` is a wrapper
  script (`pliron-rustup-compat`) and statically links unprefixed jemalloc,
  default massif (without `--pages-as-heap=yes`) only sees KB of libc allocs.
  Pass `--pages-as-heap=yes --trace-children=yes`, and read the peak detailed
  snapshot (`--ignore-fn=_dl_map_object_deps` hides the dynamic linker's
  `librustc_driver.so`/`librustc_codegen_pliron.so` mmaps):

    nix develop -c bash -c '
      VG=$(command -v valgrind || ls /nix/store/*-valgrind-*/bin/valgrind | tail -n1)
      MSP=$(command -v ms_print || ls /nix/store/*-valgrind-*/bin/ms_print | tail -n1)
      "$VG" --tool=massif --pages-as-heap=yes --trace-children=yes \\
        --ignore-fn=_dl_map_object_deps \\
        --massif-out-file=/tmp/massif.%p.out --quiet \\
        rustc -O --crate-type rlib --edition 2021 bench/wasm/lib.rs --out-dir /tmp/m-out \\
        -Zcodegen-backend=$PWD/target/release/librustc_codegen_pliron.so
      BIG=$(ls -S /tmp/massif.*.out | head -n1)
      "$MSP" "$BIG" | awk "/\\(peak\\)/{f=1} f" | head -n 60
    '

  Replace `bench/wasm/lib.rs` args with any `ctime.py` crate command for larger
  crates (expect ~15-30x slowdown under massif). Note `ms_print` exits 141 if
  piped straight to `head` under `set -o pipefail`. For low-overhead internal
  pliron phase marks without valgrind, pass `PLIRON_MEM_MARK=1`.
"""


def parse_extra(spec):
    """Parse NAME:K=V,-Cflag,... into (name, extra_args, extra_env, is_stock)."""
    if ":" not in spec:
        sys.exit(f"invalid --add spec {spec!r}: expected NAME:K=V,...")
    name, rest = spec.split(":", 1)
    args, env, is_stock = [], {}, False
    for tok in filter(None, rest.split(",")):
        if tok == "stock":
            is_stock = True
        elif tok.startswith("-"):
            args.append(tok)
        elif "=" in tok:
            k, v = tok.split("=", 1)
            env[k] = v
        else:
            sys.exit(f"invalid token {tok!r} in --add {spec!r}")
    return (name, args, env, is_stock)


def strip_cgu_args(args):
    """Drop existing -C codegen-units=... / -Ccodegen-units=... pairs."""
    out, i = [], 0
    while i < len(args):
        a = args[i]
        if a == "-C" and i + 1 < len(args) and args[i + 1].startswith("codegen-units="):
            i += 2
            continue
        if a.startswith("-Ccodegen-units="):
            i += 1
            continue
        out.append(a)
        i += 1
    return out


def run_variant(base_args, extra_args, extra_env, backend, runs, use_fresh_stepcache):
    args = strip_cgu_args(base_args) + extra_args if any("codegen-units=" in x for x in extra_args) else base_args + extra_args
    rss_vals, wall_vals, size_vals, errs = [], [], [], []
    sc_ctx = tempfile.TemporaryDirectory(prefix="memattr-sc-") if use_fresh_stepcache else None
    try:
        xenv = dict(extra_env)
        if sc_ctx:
            xenv["PLIRON_STEPCACHE_DIR"] = sc_ctx.name
        for _ in range(runs):
            with tempfile.TemporaryDirectory(prefix="memattr-out-") as tmp:
                dt, rss, size, err = ctime.time_one(args, backend, tmp, xenv=xenv)
                if dt is None or rss is None:
                    errs.append(err.strip().splitlines()[-1] if err.strip() else "failed")
                    continue
                rss_vals.append(rss)
                wall_vals.append(dt)
                if size is not None:
                    size_vals.append(size)
    finally:
        if sc_ctx:
            sc_ctx.cleanup()
    if not rss_vals:
        return {"ok": False, "error": errs[0] if errs else "no samples"}
    return {
        "ok": True,
        "runs": len(rss_vals),
        "rss_med_mib": statistics.median(rss_vals) / MIB,
        "rss_min_mib": min(rss_vals) / MIB,
        "rss_max_mib": max(rss_vals) / MIB,
        "wall_med_ms": statistics.median(wall_vals) * 1000.0,
        "size_bytes": int(statistics.median(size_vals)) if size_vals else None,
        "rss_samples": rss_vals,
        "wall_samples_ms": [w * 1000.0 for w in wall_vals],
    }


def render_markdown(rev, plat, crates, results):
    lines = [
        f"# Memory attribution (`{rev}`, `{plat}`)",
        "",
        f"Measured: {time.strftime('%Y-%m-%d %H:%M:%S UTC', time.gmtime())}",
        "",
    ]
    for crate in crates:
        rows = results.get(crate, [])
        if not rows:
            continue
        by = {r["variant"]: r for r in rows if r.get("ok")}
        def_r = by.get("default")
        stk_r = by.get("stock")
        lines += [
            f"## `{crate}`",
            "",
            "| variant | med RSS (MiB) | range (MiB) | wall (ms) | Δ vs default (MiB) | Δ (%) | vs LLVM (x) | size (KB) |",
            "|---|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for r in rows:
            v = r["variant"]
            if not r.get("ok"):
                lines.append(f"| `{v}` | FAIL | - | - | - | - | - | {r.get('error', '')} |")
                continue
            rm = r["rss_med_mib"]
            rng = f"{r['rss_min_mib']:.1f}–{r['rss_max_mib']:.1f}"
            dm = f"{rm - def_r['rss_med_mib']:+.1f}" if def_r else "-"
            dp = f"{(rm / def_r['rss_med_mib'] - 1) * 100:+.1f}%" if def_r and def_r["rss_med_mib"] > 0 else "-"
            vl = f"{rm / stk_r['rss_med_mib']:.2f}x" if stk_r and stk_r["rss_med_mib"] > 0 else "-"
            sk = f"{r['size_bytes'] / 1024:.1f}" if r.get("size_bytes") is not None else "-"
            lines.append(f"| `{v}` | {rm:.1f} | {rng} | {r['wall_med_ms']:.0f} | {dm} | {dp} | {vl} | {sk} |")
        lines.append("")
    lines.append(HEAP_NOTE.strip())
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--crates", default=",".join(DEFAULT_CRATES), help="comma-separated ctime-v3 input names")
    ap.add_argument("--matrix", choices=("full", "quick"), default="full")
    ap.add_argument("--only-variants", default="", help="comma-separated subset of variant names")
    ap.add_argument("--add", action="append", default=[], help="extra variant NAME:K=V,-Cflag,... (repeatable)")
    ap.add_argument("--runs", type=int, default=2, help="repetitions per (crate, variant)")
    ap.add_argument("--dylib", default=os.path.join(ROOT, f"target/release/{ctime.LIB}rustc_codegen_pliron.{ctime.SO}"))
    ap.add_argument("--json", default="", help="write structured JSON report to PATH")
    ap.add_argument("--md", default="", help="write markdown report to PATH")
    ap.add_argument("--heap-cmd", action="store_true", help="print tested big-vps massif one-liner and exit")
    ap.add_argument("--dry-run", action="store_true", help="validate inputs and print planned matrix without running")
    a = ap.parse_args()

    if a.heap_cmd:
        print(HEAP_NOTE.strip())
        return

    dylib = os.path.abspath(a.dylib)
    if not a.dry_run and not os.path.isfile(dylib):
        sys.exit(f"missing backend dylib at {dylib}")

    crates = [c.strip() for c in a.crates.split(",") if c.strip()]
    only = {v.strip() for v in a.only_variants.split(",") if v.strip()}
    variants = list(FULL_VARIANTS)
    if a.matrix == "quick" and not only:
        variants = [v for v in variants if v[0] in QUICK_NAMES]
    if only:
        variants = [v for v in variants if v[0] in only]
    for spec in a.add:
        variants.append(parse_extra(spec))

    rev = subprocess.run(["git", "-C", ROOT, "rev-parse", "--short=8", "HEAD"],
                         capture_output=True, text=True).stdout.strip() or "unknown"
    plat = f"{os.uname().machine}-{sys.platform}" if hasattr(os, "uname") else sys.platform

    if a.dry_run:
        print(f"memattr dry-run: rev={rev} plat={plat} dylib={dylib} ({'OK' if os.path.isfile(dylib) else 'MISSING'})")
        print(f"  crates   ({len(crates)}): {', '.join(crates)}")
        print(f"  variants ({len(variants)}): {', '.join(v[0] for v in variants)}")
        print(f"  runs/cell: {a.runs}")
        print("\n" + HEAP_NOTE.strip())
        return

    all_inputs = ctime.inputs(v1=False, v2=False)
    missing = [c for c in crates if c not in all_inputs]
    if missing:
        print(f"WARN: skipping unavailable ctime-v3 inputs: {', '.join(missing)}", file=sys.stderr)
    crates = [c for c in crates if c in all_inputs]

    results = {}
    for crate in crates:
        print(f"\n=== {crate} ({len(variants)} variants x {a.runs} runs) ===", flush=True)
        rows = []
        def_rss = stk_rss = None
        for name, extra_args, extra_env, is_stock in variants:
            backend = None if is_stock else dylib
            fresh_sc = name == "stepcache-1"
            r = run_variant(all_inputs[crate], extra_args, extra_env, backend, a.runs, fresh_sc)
            r["variant"] = name
            r["args"] = extra_args
            r["env"] = extra_env
            rows.append(r)
            if r["ok"]:
                if name == "default":
                    def_rss = r["rss_med_mib"]
                elif name == "stock":
                    stk_rss = r["rss_med_mib"]
                d_str = f"{r['rss_med_mib'] - def_rss:+.1f} MiB" if def_rss is not None and name != "default" else ""
                l_str = f"({r['rss_med_mib'] / stk_rss:.2f}x L)" if stk_rss and name != "stock" else ""
                print(f"  {name:15} {r['rss_med_mib']:6.1f} MiB  [{r['rss_min_mib']:5.1f}-{r['rss_max_mib']:5.1f}]  "
                      f"{r['wall_med_ms']:6.0f}ms  {d_str:11} {l_str}", flush=True)
            else:
                print(f"  {name:15} FAIL ({r.get('error', '')})", flush=True)
        results[crate] = rows

    md = render_markdown(rev, plat, crates, results)
    print("\n" + md)
    if a.json:
        os.makedirs(os.path.dirname(os.path.abspath(a.json)), exist_ok=True)
        json.dump({"rev": rev, "platform": plat, "runs": a.runs, "crates": crates, "results": results,
                   "when": int(time.time())}, open(a.json, "w"), indent=1)
    if a.md:
        os.makedirs(os.path.dirname(os.path.abspath(a.md)), exist_ok=True)
        open(a.md, "w").write(md)


if __name__ == "__main__":
    main()
