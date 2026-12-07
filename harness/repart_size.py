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
import argparse, collections, glob, os, pathlib, shutil, subprocess, sys, tempfile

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
    env["CARGO_TARGET_DIR"] = target_dir
    env["RUSTC_WRAPPER"] = ""
    if mode != "off":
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
    name = os.path.basename(crate).split("-")[0].replace("-", "_")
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


def measure(rlib, ar, objdump, nm):
    td = tempfile.mkdtemp(prefix="repart-size-")
    try:
        subprocess.check_call([ar, "x", os.path.abspath(rlib)], cwd=td,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        objs = sorted(str(p) for p in pathlib.Path(td).glob("*.o"))
        per_obj = [section_sizes(objdump, o) for o in objs]
        slots = [s["__text"] + s[".text"] for s in per_obj]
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
                "object_bytes": nbytes, "duplicate_strong": dups, "sections": sections}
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
    return 0


if __name__ == "__main__":
    sys.exit(main())
