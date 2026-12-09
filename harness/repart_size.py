#!/usr/bin/env python3
"""Measure backend-owned repartitioning on one crate's object output.

  harness/repart_size.py [--crate PATH] [--modes off,identity,on]
                         [--codegen-units 8] [--prefix target/repart-size]

Builds the crate once per mode in release mode (non-incremental, so
PLIRON_REPART can activate), extracts the crate rlib, and reports summed
text bytes, per-slot text bytes, object bytes, and duplicate strong object
bindings. `identity` is the control: same ownership path, no root movement.
The memchr default is the spike's falsification case; fetch it once with
`harness/crates.py --only memchr` if target/crates/src is empty.
"""
import argparse, collections, glob, math, os, pathlib, re, shutil, subprocess, sys, tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import backend_path


def host():
    for line in subprocess.check_output(["rustc", "-vV"], text=True).splitlines():
        if line.startswith("host: "):
            return line[6:]
    raise RuntimeError("rustc -vV: no host line")


def llvm_tool(name):
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    return os.path.join(sysroot, "lib", "rustlib", host(), "bin", name)


def default_crate():
    hits = sorted(glob.glob(os.path.join(ROOT, "target", "crates", "src", "memchr-*", "Cargo.toml")))
    if hits:
        return os.path.dirname(hits[-1])
    sys.exit("repart_size.py: no cached memchr source; run harness/crates.py --only memchr or pass --crate")


def build(crate, mode, target_dir, units, extra_env):
    env = os.environ.copy()
    # Outside PLIRON_* state must not silently leak into a comparison side.
    for k in list(env):
        if k.startswith("PLIRON_"):
            del env[k]
    env.update(extra_env)
    env["PLIRON_STATS"] = "1"
    env["PLIRON_REPART_DUMP"] = "items"
    env["RUSTUP_TOOLCHAIN"] = open(os.path.join(ROOT, "rust-toolchain.toml")).read().split('channel = "')[1].split('"')[0]
    env["CARGO_TARGET_DIR"] = target_dir
    env["RUSTC_WRAPPER"] = ""
    if mode == "off":
        env["PLIRON_REPART"] = "0"
    else:
        env["PLIRON_REPART"] = {"identity": "identity", "on": "1"}.get(mode, mode)
    be = backend_path.backend_path(env=env)
    env["RUSTFLAGS"] = f"-Zcodegen-backend={be} -C codegen-units={units}"
    log = os.path.join(target_dir + "-build.log")
    os.makedirs(target_dir, exist_ok=True)
    with open(log, "w") as f:
        r = subprocess.run(
            ["cargo", "build", "-q", "--release", "--offline"],
            cwd=crate, env=env, stdout=subprocess.DEVNULL, stderr=f,
        )
    if r.returncode:
        sys.exit(f"repart_size.py: cargo build failed for {mode}; see {log}")
    return log


def rlib_for(crate, target_dir):
    base = os.path.basename(crate)
    base = re.sub(r"-\d+(?:\.\d+)*(?:[+.-].*)?$", "", base)
    name = base.replace("-", "_")
    hits = glob.glob(os.path.join(target_dir, "release", "deps", f"lib{name}-*.rlib"))
    hits += glob.glob(os.path.join(target_dir, "release", f"lib{name}.rlib"))
    if not hits:
        sys.exit(f"repart_size.py: no lib{name}*.rlib under {target_dir}")
    return max(hits, key=os.path.getmtime)


def section_sizes(objdump, obj):
    out = subprocess.check_output([objdump, "--section-headers", obj], text=True)
    sizes = collections.Counter()
    for line in out.splitlines():
        p = line.split()
        if len(p) >= 3 and p[0].isdigit():
            try:
                sizes[p[1]] += int(p[2], 16)
            except ValueError:
                pass
    return sizes


def parse_plan(log):
    rows = []
    try:
        text = open(log).read()
    except OSError:
        return rows
    for line in text.splitlines():
        if "repart item " not in line:
            continue
        row = {}
        for tok in line.split("repart item ", 1)[1].split():
            if "=" not in tok:
                continue
            k, v = tok.split("=", 1)
            row[k] = v
        if not all(k in row for k in ("slot", "sym", "mir", "inlined", "linkage", "vis", "role")):
            continue
        row["mir"] = int(row["mir"])
        row["inlined"] = row["inlined"] == "true"
        # Structural measurement keys appended by src/repart.rs. Keep them
        # numeric so feature/survival joins need no per-field plumbing.
        for k in ("occ", "blocks", "stmts", "mcalls", "icalls", "loopy", "uses", "wuses",
                  "callers", "rcallers", "ccallers", "dcallers", "drcallers", "dccallers", "inl", "cold", "glue", "traitimpl"):
            if k in row:
                row[k] = int(row[k])
        rows.append(row)
    return rows


def infer_symbol_sizes(nm, obj, text_size):
    try:
        out = subprocess.check_output([nm, "--defined-only", obj], text=True, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        return {}
    rows = []
    for line in out.splitlines():
        p = line.split()
        if len(p) >= 3 and p[1] in ("t", "T"):
            try:
                addr = int(p[0], 16)
            except ValueError:
                continue
            # Mach-O object temporaries and backend helper symbols can carry
            # text-looking bindings outside __text. They are not mono items
            # and, worse, would corrupt next-symbol size inference.
            if addr < text_size and "ltmp" not in p[2] and not p[2].lstrip("_").startswith("pliron_"):
                rows.append((addr, p[2]))
    by_addr = collections.defaultdict(list)
    for addr, sym in rows:
        by_addr[addr].append(sym)
    addrs = sorted(by_addr)
    sizes = {}
    for i, addr in enumerate(addrs):
        end = addrs[i + 1] if i + 1 < len(addrs) else text_size
        # Aliases share one body. Charge it to the first name and give the
        # rest zero rather than double-counting one emitted body.
        for j, sym in enumerate(sorted(by_addr[addr])):
            sizes[sym] = max(0, end - addr) if j == 0 else 0
    return sizes


def rank(xs):
    order = sorted(range(len(xs)), key=lambda i: xs[i])
    out = [0.0] * len(xs)
    i = 0
    while i < len(xs):
        j = i + 1
        while j < len(xs) and xs[order[j]] == xs[order[i]]:
            j += 1
        r = (i + j - 1) / 2 + 1
        for k in range(i, j):
            out[order[k]] = r
        i = j
    return out


def corr(xs, ys):
    if len(xs) < 2:
        return float("nan")
    mx, my = sum(xs) / len(xs), sum(ys) / len(ys)
    vx = sum((x - mx) ** 2 for x in xs)
    vy = sum((y - my) ** 2 for y in ys)
    if not vx or not vy:
        return float("nan")
    return sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / math.sqrt(vx * vy)


def calibration(rows, objects):
    if not rows:
        return None
    by_slot = collections.defaultdict(dict)
    for obj in objects:
        for sym, size in obj["symbols"].items():
            for slot in {r["slot"] for r in rows}:
                if slot in obj["file"]:
                    by_slot[slot][sym] = size
                    # Mach-O adds one leading underscore to externally visible
                    # Rust symbol names.
                    if sym.startswith("_"):
                        by_slot[slot].setdefault(sym[1:], size)
    pairs = []
    missing_role = collections.Counter()
    for r in rows:
        size = by_slot.get(r["slot"], {}).get(r["sym"], 0)
        pairs.append((r, size))
        if not size:
            missing_role[r["role"]] += 1
    xs = [r["mir"] for r, _ in pairs]
    ys = [size for _, size in pairs]
    pear = corr(xs, ys)
    spear = corr(rank(xs), rank(ys))
    live_pairs = [(r["mir"], z) for r, z in pairs if z]
    live_pear = corr([x for x, _ in live_pairs], [z for _, z in live_pairs])
    inferred = sum(z for _, z in pairs)
    bins = [(0, 0), (1, 19), (20, 99), (100, 399), (400, 9999)]
    lines = []
    for lo, hi in bins:
        q = [(r, z) for r, z in pairs if lo <= r["mir"] <= hi]
        if q:
            live = sum(z > 0 for _, z in q)
            mean = sum(z for _, z in q) / len(q)
            lines.append(f"{lo}-{hi}:n{len(q)}/live{live}/mean{mean:.0f}")
    return {"n": len(pairs), "pearson": pear, "spearman": spear,
            "live_n": len(live_pairs), "live_pearson": live_pear, "inferred": inferred,
            "bins": " ".join(lines), "missing": dict(missing_role)}


def measure(rlib, ar, objdump, nm):
    td = tempfile.mkdtemp(prefix="repart-size-")
    try:
        subprocess.check_call([ar, "x", os.path.abspath(rlib)], cwd=td,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        objs = sorted(str(p) for p in pathlib.Path(td).glob("*.o"))
        per_obj = [section_sizes(objdump, o) for o in objs]
        slots = [s["__text"] + s[".text"] for s in per_obj]
        object_rows = [{"file": os.path.basename(o), "symbols": infer_symbol_sizes(nm, o, slots[i])}
                       for i, o in enumerate(objs)]
        sections = sum(per_obj, collections.Counter())
        nbytes = sum(os.path.getsize(o) for o in objs)
        # `nm -A`: file address type name. Uppercase bindings are global;
        # W is mergeable/weak and U is undefined. A repeated remaining strong
        # binding is the xcgulink failure class at object level.
        defs = {}
        if objs:
            out = subprocess.check_output([nm, "-A", "--defined-only"] + objs, text=True,
                                          stderr=subprocess.DEVNULL)
            for line in out.splitlines():
                p = line.split()
                if len(p) >= 4 and len(p[2]) == 1 and p[2].isupper() and p[2] not in "WU":
                    # pliron's per-object NEON/libcall helpers are backend
                    # runtime artifacts, not mono-item ownership decisions.
                    if not p[3].lstrip("_").startswith("pliron_"):
                        defs.setdefault(p[3], set()).add(p[0].rsplit(":", 1)[0])
        dups = sorted(s for s, files in defs.items() if len(files) > 1)
        return {"objects": len(objs), "text": sum(slots), "slots": slots,
                "object_bytes": nbytes, "duplicate_strong": dups, "sections": sections,
                "objects_detail": object_rows}
    finally:
        shutil.rmtree(td)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--crate", default=default_crate())
    ap.add_argument("--modes", default="off,identity,on")
    ap.add_argument("--codegen-units", type=int, default=8)
    ap.add_argument("--prefix", default=os.path.join(ROOT, "target", "repart-size"))
    ap.add_argument("--env", action="append", default=[],
                    help="MODE:K=V extra backend env for one mode (repeatable)")
    args = ap.parse_args()
    mode_env = {}
    for e in args.env:
        if ":" not in e or "=" not in e.split(":", 1)[1]:
            sys.exit(f"repart_size.py: --env wants MODE:K=V, got {e!r}")
        mode, kv = e.split(":", 1)
        k, v = kv.split("=", 1)
        mode_env.setdefault(mode, {})[k] = v

    ar, objdump, nm = llvm_tool("llvm-ar"), llvm_tool("llvm-objdump"), llvm_tool("llvm-nm")
    rows = {}
    for mode in args.modes.split(","):
        mode = {"id": "identity"}.get(mode, mode)
        td = os.path.abspath(f"{args.prefix}-{mode}")
        log = build(os.path.abspath(args.crate), mode, td, args.codegen_units,
                    mode_env.get(mode, {}))
        row = measure(rlib_for(args.crate, td), ar, objdump, nm)
        row["target_dir"] = td
        row["log"] = log
        row["plan"] = parse_plan(log)
        rows[mode] = row

    base = rows.get("identity") or rows.get("off")
    for mode, row in rows.items():
        delta = ""
        if base and mode not in ("identity", "off") and base["text"]:
            d = row["text"] - base["text"]
            delta = f" vs identity {d:+d} ({100*d/base['text']:+.2f}%)"
        print(f"{mode}: text={row['text']} objects={row['objects']} object-bytes={row['object_bytes']} slots={row['slots']}{delta}")
        print(f"  duplicate-strong={len(row['duplicate_strong'])} target={row['target_dir']} log={row['log']}")
        if base and mode not in ("identity", "off"):
            deltas = [(name, row["sections"].get(name, 0) - base["sections"].get(name, 0))
                      for name in set(row["sections"]) | set(base["sections"])]
            top = sorted((x for x in deltas if x[1]), key=lambda x: abs(x[1]), reverse=True)[:5]
            if top:
                print("  section-delta-vs-identity " + " ".join(f"{n}{d:+d}" for n, d in top))
        cal = calibration(row.get("plan", []), row.get("objects_detail", []))
        if cal:
            print(f"  calibration rows={cal['n']} live={cal['live_n']} pearson={cal['pearson']:.3f} live-pearson={cal['live_pearson']:.3f} spearman={cal['spearman']:.3f} inferred-text={cal['inferred']} zero-by-role={cal['missing']}")
            print(f"  mir-bins {cal['bins']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
