#!/usr/bin/env -S python3 -I
"""One crate's rustc, captured once and replayed: the input of a census
profile or of a one-rustc A/B, kept on disk so it does not rot.

  harness/census/capture.py setup CRATE            # fetch, build deps, capture
  harness/census/capture.py stat CRATE [--backend SO|stock] [--reps N]
                                       [--record OUT] [--cache DIR] [K=V ...]
                                       [-- RUSTC ARGS]
  harness/census/capture.py cmd CRATE [--backend SO]   # the shell line
  harness/census/capture.py list

`setup` fetches the crate's tree (ripgrep: the git checkout
`harness/crates.py` uses; polars_core: a scratch crate depending on
polars), builds it with stock rustc (`cargo build --release`,
`CARGO_INCREMENTAL=0`, no other wrapper) through this script as
`RUSTC_WRAPPER`, and saves the target crate's argv, working directory and
cargo environment to `target/census/<crate>/cmd.json`. The dependency
artifacts stay in `target/census/<crate>/target`: the captured line names
them (`--extern`, `-L dependency=`), so do not delete that directory
(`harness/disk.sh --sweep` leaves `target/census` alone). Dependencies are
stock-built, as in every census so far: only the target crate goes
through the backend under test.

`stat` runs the captured line with a fresh `--out-dir` and, for a pliron
backend, a fresh `PLIRON_CACHE_DIR` (cold step cache) and the given
`PLIRON_*` settings, under `perf stat` on Linux (insn:u, insn:k, minor
faults; `$PERF` or `perf` on PATH) or `/usr/bin/time -l` on macOS
(instructions retired, peak RSS), and prints a hash of the outputs (every
file of the out-dir but `.d`; an rlib is unpacked and its members hashed,
so the archive's own timestamps do not count). `--record OUT` profiles
instead (`perf record -e instructions:u -c 2000000 --call-graph fp`, the
census recipe in README.md; build the backend with frame pointers).
`--cache DIR` keeps the step cache in DIR across runs instead (a second
run with the same DIR is a rebuild with every function's steps cached).
`--log FILE` keeps rustc's stderr (with `PLIRON_TRACE`, the backend's
log), `--out DIR` the out-dir (with `--reps N`, `FILE.i`/`DIR.i`). `--backend` defaults to the release dylib of this tree. Arguments after
`--` are appended to the rustc line (a later `-C debuginfo=0` overrides
the captured one; an `--emit=` replaces cargo's: `--emit=metadata` is the
frontend alone).

Crates (`CRATES` below): `rg` (ripgrep 16.0.0's binary, the 12-23 census
and attribution crate), `polars_core` (polars 0.55.2, the campaign's
large crate), `syn` (syn 2, a mid-sized library). A new crate is one
entry: how to get the tree, the cargo arguments, the crate name.
"""
import json, os, platform, shlex, shutil, subprocess, sys, tempfile, hashlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "harness"))
OUT = os.path.join(ROOT, "target", "census")
TOOLCHAIN = "nightly-2026-12-19"


def _rg():
    import crates
    return crates.fetch_git("ripgrep", "16.0.0", "https://github.com/BurntSushi/ripgrep", "16.0.0")


def _scratch(dep):
    def get(name):
        d = os.path.join(OUT, name, "proj")
        os.makedirs(os.path.join(d, "src"), exist_ok=True)
        with open(os.path.join(d, "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "census-{name.replace("_", "-")}"\nversion = "0.1.0"\n'
                    f'edition = "2021"\n[dependencies]\n{dep}\n[workspace]\n')
        with open(os.path.join(d, "src", "main.rs"), "w") as f:
            f.write("fn main() {}\n")
        return d
    return get


# crate name -> (tree getter, cargo build args)
CRATES = {
    "rg": (lambda name: _rg(), ["--bin", "rg"]),
    "polars_core": (_scratch('polars = "=0.55.2"'), []),
    "syn": (_scratch('syn = { version = "=2.0.119", features = ["full"] }'), []),
}

KEEP_ENV = ("CARGO", "OUT_DIR", "DEP_", "RUSTC_BOOTSTRAP")
DROP_ENV = ("CARGO_MAKEFLAGS",)  # jobserver fds of the capturing build


def wrapper(argv):
    """RUSTC_WRAPPER mode: argv = [rustc, args..]."""
    want = os.environ["CENSUS_CAPTURE_CRATE"]
    if "--crate-name" in argv:
        i = argv.index("--crate-name")
        if argv[i + 1] == want and "build_script_build" not in argv:
            env = {k: v for k, v in os.environ.items()
                   if k.startswith(KEEP_ENV) and k not in DROP_ENV}
            with open(os.environ["CENSUS_CAPTURE_OUT"], "w") as f:
                json.dump({"argv": argv, "cwd": os.getcwd(), "env": env}, f, indent=1)
    os.execvp(argv[0], argv)


def setup(name):
    get, args = CRATES[name]
    tree = get(name)
    d = os.path.join(OUT, name)
    os.makedirs(d, exist_ok=True)
    cmdf = os.path.join(d, "cmd.json")
    if os.path.exists(cmdf):
        os.remove(cmdf)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, CARGO_INCREMENTAL="0",
               CARGO_TARGET_DIR=os.path.join(d, "target"),
               RUSTC_WRAPPER=os.path.abspath(__file__),
               CENSUS_CAPTURE_CRATE=name, CENSUS_CAPTURE_OUT=cmdf)
    for k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC"):
        env.pop(k, None)
    # A finished build would skip the target crate: make cargo rebuild it.
    subprocess.run(["cargo", "clean", "--release", "-p", CRATE_PKG.get(name, name)], cwd=tree,
                   env=env, stderr=subprocess.DEVNULL)
    r = subprocess.run(["cargo", "build", "--release", *args], cwd=tree, env=env)
    if r.returncode or not os.path.exists(cmdf):
        sys.exit(f"setup {name}: cargo rc={r.returncode}, captured={os.path.exists(cmdf)}")
    print(cmdf)


CRATE_PKG = {"rg": "ripgrep", "polars_core": "polars-core"}


def default_backend():
    for ext in ("so", "dylib"):
        p = os.path.join(ROOT, "target", "release", f"librustc_codegen_pliron.{ext}")
        if os.path.exists(p):
            return p
    return None


def load(name):
    cmdf = os.path.join(OUT, name, "cmd.json")
    if not os.path.exists(cmdf):
        sys.exit(f"no capture for {name}: run `{sys.argv[0]} setup {name}`")
    return json.load(open(cmdf))


def replay_argv(c, outdir, backend, extra=()):
    a = list(c["argv"])
    i = a.index("--out-dir")
    a[i + 1] = outdir
    a = [x for j, x in enumerate(a) if not (x.startswith("incremental=") and a[j - 1] == "-C")]
    if backend != "stock":
        a.append(f"-Zcodegen-backend={backend}")
    if any(x.startswith("--emit") for x in extra):  # emits accumulate: replace cargo's
        a = [x for x in a if not x.startswith("--emit")]
    return a + list(extra)


def debuginfo_on(argv):
    """Whether the rustc line asks for debug info (the last setting wins)."""
    on = False
    for i, x in enumerate(argv):
        v = None
        if x == "-g":
            on = True
        elif x.startswith("-Cdebuginfo="):
            v = x.split("=", 1)[1]
        elif x.startswith("debuginfo=") and i and argv[i - 1] == "-C":
            v = x.split("=", 1)[1]
        if v is not None:
            on = v not in ("0", "none", "false", "n", "no", "off")
    return on


# macOS links a -g binary with a debug map: the absolute path and mtime of
# every object it read. The out-dir is fresh per run, so the binary differs
# each time while the objects are equal. For such a build the linker is a
# wrapper that keeps the CGU objects in OUT/objs, and the hash covers those
# instead of linked files (no extension, .dylib).
KEEPOBJ_LINKER = """#!/bin/sh
for a in "$@"; do case $a in *.rcgu.o) cp "$a" "$CAPTURE_OBJS/" || exit 1;; esac; done
exec cc "$@"
"""


def out_hash(outdir, keepobj=False):
    h = hashlib.sha256()
    files = []
    objs = os.path.join(outdir, "objs")
    if keepobj:
        for f in sorted(os.listdir(objs)):
            h.update(f.encode())
            h.update(hashlib.sha256(open(os.path.join(objs, f), "rb").read()).digest())
            files.append("objs/" + f)
    for f in sorted(os.listdir(outdir)):
        p = os.path.join(outdir, f)
        if f.endswith(".d") or not os.path.isfile(p):
            continue
        if keepobj and ("." not in f or f.endswith(".dylib")):
            continue
        if f.endswith(".rlib"):
            x = tempfile.mkdtemp(dir=outdir)
            subprocess.run(["ar", "x", os.path.abspath(p)], cwd=x, check=True)
            for m in sorted(os.listdir(x)):
                os.chmod(os.path.join(x, m), 0o644)  # macOS ar: __.SYMDEF comes out 0
                h.update(m.encode())
                h.update(hashlib.sha256(open(os.path.join(x, m), "rb").read()).digest())
            shutil.rmtree(x)
        else:
            h.update(f.encode())
            h.update(hashlib.sha256(open(p, "rb").read()).digest())
        files.append(f)
    return h.hexdigest()[:16], files


def measure(name, backend, kv, record=None, extra=(), keep_cache=None, keep_log=None, keep_out=None):
    c = load(name)
    inc = next((x.split("incremental=", 1)[1] for x in extra if "incremental=" in x), None)
    if inc:
        # An incremental build gets one out-dir for every build, as under
        # cargo: stock rustc reuses no CGU of a debuginfo build whose
        # out-dir moved since the last session (rg at -O0 -Cdebuginfo=2:
        # warm 14.4G with a fresh dir, about 2G with this one).
        od = inc.rstrip("/") + ".out"
        shutil.rmtree(od, ignore_errors=True)
        os.makedirs(od)
    else:
        od = tempfile.mkdtemp(prefix=f"census-{name}-")
    cache = keep_cache or tempfile.mkdtemp(prefix="census-cache-")
    env = dict(os.environ)
    for k in list(env):
        if k.startswith("PLIRON_") or k.startswith("CARGO"):
            del env[k]
    env.update(c["env"])
    env.update(RUSTUP_TOOLCHAIN=TOOLCHAIN, PLIRON_CACHE_DIR=cache,
               RUSTC_ICE=os.path.join(ROOT, "target", "ices"))
    # A census measures the compiler: the CGU tier only when asked for.
    env["PLIRON_CGUCACHE"] = "0"
    env.update(kv)
    argv = replay_argv(c, od, backend, extra)
    keepobj = platform.system() == "Darwin" and debuginfo_on(argv)
    if keepobj:
        os.makedirs(os.path.join(od, "objs"))
        wrap = od + ".cc"
        open(wrap, "w").write(KEEPOBJ_LINKER)
        os.chmod(wrap, 0o755)
        env["CAPTURE_OBJS"] = os.path.join(od, "objs")
        argv += ["-C", f"linker={wrap}"]
    res = {}
    linux = platform.system() == "Linux"
    perf = os.environ.get("PERF", "perf")
    if record:
        pre = [perf, "record", "-q", "-e", "instructions:u", "-c", "2000000", "--call-graph", "fp",
               "-o", record, "--"]
    elif linux:
        sf = od + ".perf"
        pre = [perf, "stat", "-x,", "-e", "instructions:u,instructions:k,minor-faults", "-o", sf, "--"]
    else:
        sf = od + ".time"
        pre = ["/usr/bin/time", "-l", "-o", sf]
    log = od + ".log"
    with open(log, "w") as lf:
        r = subprocess.run(pre + argv, cwd=c["cwd"], env=env, stdout=lf, stderr=lf)
    res["rc"] = r.returncode
    if r.returncode:
        res["log"] = log
    if not record:
        for line in open(sf):
            if linux:
                parts = line.strip().split(",")
                if len(parts) > 2 and parts[0].replace(".", "").isdigit():
                    res[{"instructions:u": "insn_u", "instructions:k": "insn_k",
                         "minor-faults": "faults"}.get(parts[2], parts[2])] = int(float(parts[0]))
            else:
                w = line.split()
                if "instructions retired" in line:
                    res["insn"] = int(w[0])
                elif "maximum resident set size" in line:
                    res["rss_mib"] = int(w[0]) // (1 << 20)
                elif line.strip().endswith(" user"):
                    res["user_s"] = float(w[2])
        os.remove(sf)
    res["hash"], res["files"] = out_hash(od, keepobj)
    if keepobj:
        os.remove(od + ".cc")
    if keep_out:
        shutil.rmtree(keep_out, ignore_errors=True)
        shutil.move(od, keep_out)
    else:
        shutil.rmtree(od)
    if not keep_cache:
        shutil.rmtree(cache)
    if keep_log:
        shutil.move(log, keep_log)
    elif not r.returncode:
        os.remove(log)
    return res


def parse(args):
    backend, reps, record, kv, rest, cache, keep_log, keep_out = default_backend(), 1, None, {}, [], None, None, None
    if "--" in args:
        i = args.index("--")
        args, rest = args[:i], args[i + 1:]
    it = iter(args)
    for a in it:
        if a == "--backend":
            backend = next(it)
        elif a == "--reps":
            reps = int(next(it))
        elif a == "--record":
            record = next(it)
        elif a == "--cache":
            cache = os.path.abspath(next(it))
        elif a == "--log":
            keep_log = os.path.abspath(next(it))
        elif a == "--out":
            keep_out = os.path.abspath(next(it))
        elif "=" in a and not a.startswith("-"):
            k, v = a.split("=", 1)
            kv[k] = v
        else:
            sys.exit(f"unknown argument {a}")
    if backend is None:
        sys.exit("no release backend: cargo build --release, or --backend SO|stock")
    if backend != "stock":
        backend = os.path.abspath(backend)
    return backend, reps, record, kv, rest, cache, keep_log, keep_out


def main():
    if len(sys.argv) > 1 and "CENSUS_CAPTURE_CRATE" in os.environ:
        return wrapper(sys.argv[1:])
    if len(sys.argv) < 2 or sys.argv[1] not in ("setup", "stat", "cmd", "list"):
        sys.exit(__doc__)
    op = sys.argv[1]
    if op == "list":
        for n in CRATES:
            print(n, "captured" if os.path.exists(os.path.join(OUT, n, "cmd.json")) else "-")
        return
    name = sys.argv[2]
    if name not in CRATES:
        sys.exit(f"unknown crate {name}; known: {', '.join(CRATES)}")
    if op == "setup":
        return setup(name)
    backend, reps, record, kv, extra, cache, keep_log, keep_out = parse(sys.argv[3:])
    if op == "cmd":
        c = load(name)
        env = " ".join(f"{k}={shlex.quote(v)}" for k, v in sorted(c["env"].items()))
        print(f"cd {shlex.quote(c['cwd'])} && env {env} RUSTUP_TOOLCHAIN={TOOLCHAIN} "
              f"PLIRON_CACHE_DIR=$(mktemp -d) "
              + shlex.join(replay_argv(c, "@OUTDIR@", backend, extra)).replace("@OUTDIR@", '"$OUTDIR"'))
        return
    for i in range(reps):
        r = measure(name, backend, kv, record, extra, cache,
                    keep_log and (keep_log if reps == 1 else f"{keep_log}.{i}"),
                    keep_out and (keep_out if reps == 1 else f"{keep_out}.{i}"))
        r.pop("files")
        print(json.dumps({"crate": name, "backend": os.path.basename(backend), "extra": extra,
                          **{k: v for k, v in kv.items()}, **r}), flush=True)


if __name__ == "__main__":
    main()
