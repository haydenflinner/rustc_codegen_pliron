#!/usr/bin/env -S python3 -I
"""Whole-build compile cost of popular crates: stock rustc (LLVM) against
the pliron backend, the full dependency tree, `cargo build --release`.

  harness/popctime.py [--only a,b] [--runs N] [--jobs J] [--dylib PATH]
                      [--json OUT]

`harness/ctime.py` times one rustc on one crate with its dependencies
prebuilt by stock. This times what a user waits for on a first build of
a real crate: every dependency, build script and proc macro goes through
the backend under test, from a clean target dir. Per side and run:

  wall   cargo's wall time
  cpu    user + system time of cargo and every rustc it ran (`wait4`)
  rss    the largest peak RSS among them (`wait4`'s `ru_maxrss` covers the
         waited-for descendants: in practice the biggest rustc)
  insn   (`--perf PERF`, Linux) user-space instructions retired by cargo
         and every process under it (`perf stat -e instructions:u`):
         unlike cpu, not moved by other load on the host; the JSON also
         keeps `insn_k` (kernel instructions) and `faults` (minor page
         faults), which an allocator setting moves
  text   `__text`/`.text` bytes of every rlib, dylib and binary cargo
         built (`release/deps`, or `release/build/*/*/out` in cargo's new
         layout; proc macros and build scripts included; `llvm-size`, as
         ctime.py)

The pliron side gets the keyed dylib copy (`backend_path.py`), a fresh
`PLIRON_CACHE_DIR` per build (a cold step cache: no hits from the
previous run), `CARGO_INCREMENTAL=0` and no rustc wrapper on both sides.
Runs interleave stock and pliron; the table shows the median of `--runs`
(default 1: these builds take minutes). Crates come from crates.io at
pinned versions (a scratch lib that depends on the crate) or, for a
binary crate, from the git checkout `harness/crates.py` fetches.

Output: a markdown table on stdout and target/popctime/popctime.json.
"""
import argparse, json, math, os, shutil, statistics, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "harness"))  # `-I` leaves the script dir out
import backend_path
from ctime import text_bytes

TOOLCHAIN = "nightly-2026-12-19"
OUT = os.path.join(ROOT, "target", "popctime")

# name -> ("dep", version, features) for a crates.io lib built through a
# scratch crate, or ("git", path under target/crates/src, cargo args).
ROSTER = {
    "ripgrep": ("git", "ripgrep-16.0.0-git", ["--bin", "rg"]),
    "rayon": ("dep", "1.12.0", []),
    "blake3": ("dep", "1.8.7", []),
    "zstd": ("dep", "0.14.6", []),
    "image": ("dep", "0.25.10", []),
    "csv": ("dep", "1.4.0", []),
    "sha2": ("dep", "0.11.1", []),
    "httparse": ("dep", "1.10.1", []),
    "tokio": ("dep", "1.54.1", ["full"]),
    "polars": ("dep", "0.55.2", []),
}


def scratch(name, ver, feats):
    d = os.path.join(OUT, "src", f"{name}-{ver}")
    os.makedirs(os.path.join(d, "src"), exist_ok=True)
    fl = f", features = {json.dumps(feats)}" if feats else ""
    open(os.path.join(d, "Cargo.toml"), "w").write(
        f'[package]\nname = "popctime-{name}"\nversion = "0.0.0"\nedition = "2021"\n\n'
        f'[dependencies]\n{name} = {{ version = "={ver}"{fl} }}\n\n[workspace]\n')
    # Reference the crate so the lib is not empty; the build compiles the
    # whole tree either way.
    open(os.path.join(d, "src", "lib.rs"), "w").write(f"pub use {name.replace('-', '_')};\n")
    return d, []


def build(src, args, side, lib, jobs, tdir, perf=None):
    shutil.rmtree(tdir, ignore_errors=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, CARGO_TARGET_DIR=tdir,
               CARGO_INCREMENTAL="0", RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="",
               RUSTC_ICE=os.path.join(ROOT, "target", "ices"))
    sc = None
    if side == "pliron":
        env["RUSTFLAGS"] = f"-Zcodegen-backend={lib}"
        sc = tempfile.mkdtemp(prefix="popctime-sc-")
        env["PLIRON_CACHE_DIR"] = sc
    else:
        env["RUSTFLAGS"] = ""
    cmd = ["cargo", "build", "--release", "-j", str(jobs)] + args
    pf = None
    if perf:
        pf = tempfile.mktemp(prefix="popctime-perf-")
        cmd = [perf, "stat", "-x,", "-e", "instructions:u,instructions:k,minor-faults", "-o", pf, "--"] + cmd
    t = time.time()
    p = subprocess.Popen(cmd, cwd=src, env=env, stdout=subprocess.DEVNULL,
                         stderr=subprocess.PIPE, text=True)
    err = p.stderr.read()
    _, status, ru = os.wait4(p.pid, 0)
    wall = time.time() - t
    if sc:
        shutil.rmtree(sc, ignore_errors=True)
    if os.waitstatus_to_exitcode(status) != 0:
        return {"error": err[-1500:]}
    rss = ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
    # Every unit's outputs: `release/deps` in cargo's old layout,
    # `release/build/<pkg>/<hash>/out` in the new one. The copies cargo
    # puts in `release/` itself are not counted twice.
    objs = []
    for d, _, files in os.walk(os.path.join(tdir, "release")):
        if os.path.basename(d) not in ("deps", "out"):
            continue
        for f in files:
            q = os.path.join(d, f)
            if f.endswith((".rlib", ".dylib", ".so")) or \
                    ("." not in f and os.access(q, os.X_OK) and os.path.isfile(q)):
                objs.append(q)
    out = {"wall": wall, "cpu": ru.ru_utime + ru.ru_stime, "rss": rss,
           "text": text_bytes(objs), "units": len(objs)}
    if pf:
        for line in open(pf):
            f = line.strip().split(",")
            if len(f) > 2 and f[0].isdigit():
                if f[2].startswith("instructions:u") or f[2] == "instructions":
                    out["insn"] = int(f[0])
                elif f[2].startswith("instructions:k"):
                    out["insn_k"] = int(f[0])
                elif f[2].startswith("minor-faults"):
                    out["faults"] = int(f[0])
        os.unlink(pf)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--only", default="")
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=os.cpu_count())
    ap.add_argument("--dylib", default="")
    ap.add_argument("--json", default=os.path.join(OUT, "popctime.json"))
    ap.add_argument("--perf", default="", help="perf binary: also count instructions:u")
    a = ap.parse_args()
    ext = "dylib" if sys.platform == "darwin" else "so"
    raw = os.path.abspath(a.dylib) if a.dylib else \
        os.path.join(ROOT, "target", "release", f"librustc_codegen_pliron.{ext}")
    if not os.path.exists(raw):
        sys.exit(f"no backend dylib at {raw}: cargo build --release")
    lib = backend_path.backend_path(raw)
    names = [n for n in ROSTER if not a.only or n in a.only.split(",")]
    rows = {}
    for name in names:
        kind, ver, extra = ROSTER[name]
        if kind == "git":
            src = os.path.join(ROOT, "target", "crates", "src", ver)
            if not os.path.exists(os.path.join(src, "Cargo.toml")):
                print(f"{name}: no checkout at {src} (run harness/crates.py --only {name})")
                continue
            args = extra
        else:
            src, args = scratch(name, ver, extra)
        runs = {"stock": [], "pliron": []}
        for r in range(a.runs):
            order = ("stock", "pliron") if r % 2 == 0 else ("pliron", "stock")
            for side in order:
                tdir = os.path.join(OUT, "target", f"{name}-{side}")
                res = build(src, args, side, lib, a.jobs, tdir, a.perf or None)
                runs[side].append(res)
                if "error" in res:
                    print(f"{name} {side}: build failed\n{res['error']}")
                else:
                    ins = f" insn {res['insn'] / 1e9:.1f}G" if "insn" in res else ""
                    if "insn_k" in res:
                        ins += f" insn:k {res['insn_k'] / 1e9:.2f}G faults {res.get('faults', 0)}"
                    print(f"{name} {side} run {r}: wall {res['wall']:.1f}s cpu {res['cpu']:.1f}s "
                          f"rss {res['rss'] / 2**20:.0f} MiB text {res['text']}{ins}", flush=True)
        rows[name] = {"version": ver, "runs": runs}
    os.makedirs(os.path.dirname(a.json), exist_ok=True)
    json.dump({"dylib": lib, "jobs": a.jobs, "rows": rows}, open(a.json, "w"), indent=1)
    med = lambda rs, k: statistics.median(r[k] for r in rs) if rs and all(k in r for r in rs) else None
    keys = ["wall", "cpu", "rss", "text"] + (["insn"] if a.perf else [])
    hdr = "| crate | wall stock | wall pliron | wall x | cpu x | rss stock MiB | rss x | text stock | text x |"
    if a.perf:
        hdr += " insn stock | insn x |"
    print("\n" + hdr)
    print("|---" * (hdr.count("|") - 1) + "|")
    logs = {k: [] for k in keys}
    for name, row in rows.items():
        s, p = row["runs"]["stock"], row["runs"]["pliron"]
        vals = {k: (med(s, k), med(p, k)) for k in keys}
        if any(v[0] is None or v[1] is None for v in vals.values()):
            print(f"| {name} {row['version']} | build failed |")
            continue
        for k in keys:
            logs[k].append(math.log(vals[k][1] / vals[k][0]))
        x = lambda k: f"{vals[k][1] / vals[k][0]:.3f}"
        line = (f"| {name} {row['version']} | {vals['wall'][0]:.1f}s | {vals['wall'][1]:.1f}s | {x('wall')} "
                f"| {x('cpu')} | {vals['rss'][0] / 2**20:.0f} | {x('rss')} | {vals['text'][0]} | {x('text')} |")
        if a.perf:
            line += f" {vals['insn'][0] / 1e9:.1f}G | {x('insn')} |"
        print(line)
    if logs["wall"]:
        g = lambda k: f"**{math.exp(sum(logs[k]) / len(logs[k])):.3f}**"
        line = (f"| **geomean ({len(logs['wall'])})** | | | {g('wall')} | {g('cpu')} | | {g('rss')} | | {g('text')} |")
        if a.perf:
            line += f" | {g('insn')} |"
        print(line)

if __name__ == "__main__":
    main()
