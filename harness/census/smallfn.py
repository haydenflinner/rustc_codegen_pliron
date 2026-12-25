#!/usr/bin/env -S python3 -I
"""Per-function compile cost by function size: stock rustc against the
pliron backend on generated crates.

  harness/census/smallfn.py [--backend SO] [--styles a,b] [--sizes 1,4,16]
                            [--fns N] [--work W] [--reps R] [-g] [K=V ...]

Each crate is one rlib of N `pub #[inline(never)]` functions of one body
style and size (a size is a count of repeated body units), compiled as
cargo's release profile does (`-O`, 16 CGUs; `-g`: `-C debuginfo=1`, as
ripgrep builds). N is chosen so N * size is about `--work` units (default
16384), capped at `--fns`. An empty crate with the same flags is the
floor. Per crate and backend:

  insn/fn   (instructions - floor) / N: what one more function of this
            size costs
  ratio     pliron insn/fn over stock's
  front/fn  the same for `--emit=metadata` (stock): the frontend's share,
            which both sides pay
  be ratio  (pliron - front) / (stock - front): the backends alone

Instructions: `perf stat -e instructions:u` on Linux (`$PERF`), `/usr/bin/time
-l` on macOS (its count includes the kernel). The pliron side gets a fresh
`PLIRON_CACHE_DIR` per compile (cold step cache). Reading: a ratio that
grows as size falls is a per-function fixed cost; the intercept of
insn/fn against size is it.

Styles: `arith` (u64 mix rounds on two arguments: no memory), `mem`
(bounds-checked slice reads and a store through `&mut`), `call` (a call
to the previous function per unit), `glue` (an iterator chain over a
`Vec<String>` per unit: the inlined generic code real small functions
are made of).
"""
import json, os, platform, shutil, subprocess, sys, tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(ROOT, "target", "census", "smallfn")
TOOLCHAIN = "nightly-2026-12-19"


def unit(style, i, k):
    c = (i * 0x9E3779B1 + k * 0x85EBCA77) & 0xFFFFFFFF
    if style == "arith":
        return f"    x = (x ^ {c}).wrapping_mul(y | 1).rotate_left({k % 63 + 1}) ^ (x >> {k % 31 + 1});\n"
    if style == "mem":
        return (f"    x = x.wrapping_add(s[(x as usize).wrapping_add({k}) % (s.len() | 1)] ^ {c});\n"
                f"    o.v[{k % 4}] = x;\n")
    if style == "call":
        return f"    x = f{max(i - 1, 0)}(x ^ {c}, y);\n" if i else f"    x ^= {c};\n"
    if style == "glue":
        return (f"    x = x.wrapping_add(v.iter().filter(|s| s.len() > {k % 7}).map(|s| s.len() as u64)"
                f".sum::<u64>() ^ {c});\n")
    raise SystemExit(f"unknown style {style}")


SIG = {
    "arith": ("(a: u64, y: u64) -> u64", "let mut x = a;"),
    "mem": ("(s: &[u64], o: &mut O, a: u64) -> u64", "let mut x = a;"),
    "call": ("(a: u64, y: u64) -> u64", "let mut x = a ^ y;"),
    "glue": ("(v: &Vec<String>, a: u64) -> u64", "let mut x = a;"),
}


def gen(style, size, n):
    d = os.path.join(OUT, f"{style}-{size}-{n}")
    os.makedirs(d, exist_ok=True)
    sig, init = SIG[style]
    src = ["#![allow(unused)]\npub struct O { pub v: [u64; 4] }\n"]
    for i in range(n):
        body = "".join(unit(style, i, k) for k in range(size))
        src.append(f"#[inline(never)]\npub fn f{i}{sig} {{\n    {init}\n{body}    x\n}}\n")
    p = os.path.join(d, "lib.rs")
    with open(p, "w") as f:
        f.write("".join(src))
    return p


def compile_cost(src, backend, g, kv, emit=None):
    od = tempfile.mkdtemp(prefix="smallfn-")
    cache = tempfile.mkdtemp(prefix="smallfn-cache-")
    argv = ["rustc", "--edition", "2021", "--crate-type", "rlib", "--crate-name", "smallfn",
            "-O", "-C", "codegen-units=16", "--out-dir", od, src]
    if g:
        argv += ["-C", "debuginfo=1"]
    if emit:
        argv.append(f"--emit={emit}")
    if backend != "stock":
        argv.append(f"-Zcodegen-backend={backend}")
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLIRON_")}
    env.update(RUSTUP_TOOLCHAIN=TOOLCHAIN, PLIRON_CACHE_DIR=cache,
               RUSTC_ICE=os.path.join(ROOT, "target", "ices"), **kv)
    sf = od + ".stat"
    if platform.system() == "Linux":
        pre = [os.environ.get("PERF", "perf"), "stat", "-x,", "-e", "instructions:u", "-o", sf, "--"]
    else:
        pre = ["/usr/bin/time", "-l", "-o", sf]
    r = subprocess.run(pre + argv, env=env, capture_output=True, text=True)
    if r.returncode:
        raise SystemExit(f"{src} {backend}: rc={r.returncode}\n{r.stderr[-2000:]}")
    insn = None
    for line in open(sf):
        if platform.system() == "Linux":
            p = line.strip().split(",")
            if len(p) > 2 and p[2].startswith("instructions"):
                insn = int(p[0])
        elif "instructions retired" in line:
            insn = int(line.split()[0])
    size = sum(os.path.getsize(os.path.join(od, f)) for f in os.listdir(od))
    shutil.rmtree(od)
    shutil.rmtree(cache)
    os.remove(sf)
    return insn, size


def main():
    a = sys.argv[1:]
    backend = None
    styles, sizes, fns, work, reps, g, kv = ["arith", "mem", "call", "glue"], [1, 2, 4, 8, 16, 64], \
        4096, 16384, 1, False, {}
    it = iter(a)
    for x in it:
        if x == "--backend":
            backend = os.path.abspath(next(it))
        elif x == "--styles":
            styles = next(it).split(",")
        elif x == "--sizes":
            sizes = [int(s) for s in next(it).split(",")]
        elif x == "--fns":
            fns = int(next(it))
        elif x == "--work":
            work = int(next(it))
        elif x == "--reps":
            reps = int(next(it))
        elif x == "-g":
            g = True
        elif "=" in x:
            k, v = x.split("=", 1)
            kv[k] = v
        else:
            raise SystemExit(__doc__)
    if backend is None:
        for ext in ("so", "dylib"):
            p = os.path.join(ROOT, "target", "release", f"librustc_codegen_pliron.{ext}")
            if os.path.exists(p):
                backend = p
    empty = os.path.join(OUT, "empty.rs")
    os.makedirs(OUT, exist_ok=True)
    open(empty, "w").write("#![allow(unused)]\npub struct O { pub v: [u64; 4] }\n")

    def best(src, be, emit=None):
        return min(compile_cost(src, be, g, kv if be != "stock" else {}, emit) for _ in range(reps))

    floor = {be: best(empty, be)[0] for be in ("stock", backend)}
    floor["front"] = best(empty, "stock", "metadata")[0]
    print(f"floor: stock {floor['stock']/1e9:.3f}G pliron {floor[backend]/1e9:.3f}G")
    print(f"{'style':6s} {'size':>5s} {'fns':>5s} {'stock insn/fn':>14s} {'pliron insn/fn':>15s} "
          f"{'ratio':>6s} {'front/fn':>9s} {'be ratio':>8s} {'stock B':>9s} {'pliron B':>9s}")
    rows = []
    for st in styles:
        for sz in sizes:
            n = max(16, min(fns, work // sz))
            src = gen(st, sz, n)
            s_i, s_b = best(src, "stock")
            p_i, p_b = best(src, backend)
            s = (s_i - floor["stock"]) / n
            p = (p_i - floor[backend]) / n
            fr = (best(src, "stock", "metadata")[0] - floor["front"]) / n
            rows.append(dict(style=st, size=sz, fns=n, stock=s, pliron=p, front=fr,
                             stock_bytes=s_b, pliron_bytes=p_b))
            print(f"{st:6s} {sz:5d} {n:5d} {s:14.0f} {p:15.0f} {p/s:6.2f} {fr:9.0f} "
                  f"{(p-fr)/max(s-fr,1):8.2f} {s_b:9d} {p_b:9d}", flush=True)
    json.dump({"floor": floor, "rows": rows, "kv": kv, "g": g},
              open(os.path.join(OUT, "smallfn.json"), "w"), indent=1)


if __name__ == "__main__":
    main()
