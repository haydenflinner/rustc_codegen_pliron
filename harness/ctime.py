#!/usr/bin/env -S python3 -I
# r[verify verify.perf.ctime]
"""Compile-time parity: stock rustc (LLVM) vs the pliron backend on fixed inputs.

Usage: harness/ctime.py [--runs N] [--debug-dylib] [--only a,b] [--v1] [--json OUT]

Schema `ctime-v2` (default; `--v1` runs only the original 5 inputs):
  kernels         bench/wasm/lib.rs (the 16 bench kernels, ~4 kLOC) -> native rlib
  kernels-wasm    same, --target wasm32-unknown-unknown --emit obj
  regex-syntax    regex-syntax 0.8.x lib from ~/.cargo/registry (~40 kLOC) -> native rlib
  regex-wasm      same, --target wasm32-unknown-unknown --emit obj (one CGU)
  syn             syn 2.x (default features + full, ~50 kLOC) -> native rlib; its
                  deps (proc-macro2, quote, unicode-ident) are prebuilt once with
                  stock rustc into target/ctime-deps. Deep recursive AST types:
                  the input that exposed inliner blow-ups regex-syntax hid.
  aho-corasick    aho-corasick 1.1.x (~21 kLOC, sightglass regex dep) -> native rlib;
                  dep memchr prebuilt once with stock rustc into target/ctime-deps.
  regex-automata  regex-automata 0.4.x (~66 kLOC, sightglass regex core engine) ->
                  native rlib; deps memchr, aho-corasick, regex-syntax prebuilt once.
  gimli           gimli 0.33.x (~55 kLOC, DWARF reader, read+std, zero deps, ed 2024)
                  -> native rlib.
All at -O, default codegen units. Median of --runs (default 3) wall times.

The backend is the release dylib (`cargo build --release`, built first):
the debug dylib's O1 pass code inflates compile time ~1.3x and would
make every ratio look worse than it is. --debug-dylib measures it anyway.

Results print as a table and go to target/parity/ctime.json, which also
records each side's peak RSS (median, from `wait4`) and machine-code bytes
(text sections of every object written, via `llvm-size`). Where the
time goes inside one compile: rerun the pliron side with PLIRON_TIMING=1
(per-step wall, sorted) or `samply record`; for the CLIF pipeline alone,
`clif-check bench target/corpus/std` (no rustc). See docs/PARITY.md.
"""
import argparse, glob, hashlib, json, os, shutil, statistics, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def git_bash():
    """On Windows, bare `bash` resolves to the WSL stub (System32\\bash.exe)
    before Git Bash. Prefer the Git install; fall back to PATH minus stubs."""
    for c in (r"C:\Program Files\Git\bin\bash.exe",
              r"C:\Program Files (x86)\Git\bin\bash.exe",
              shutil.which("bash")):
        if c and os.path.isfile(c) and "system32" not in c.lower() \
                and "windowsapps" not in c.lower():
            return c
    return "bash"


SH = [git_bash()] if os.name == "nt" else []
SO = {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")
LIB = "" if sys.platform == "win32" else "lib"
TOOLCHAIN = open(os.path.join(ROOT, "rust-toolchain.toml")).read().split('channel = "')[1].split('"')[0]


def _real_rustc():
    """The rustup proxy spawns rustc as a child on Windows (no exec), so
    peak RSS of a `rustc` Popen is only the proxy's ~12 MB. Run the
    toolchain's real binary; RUSTUP_TOOLCHAIN stays harmless."""
    if os.name != "nt":
        return "rustc"
    try:
        env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], env=env, text=True).strip()
        cand = os.path.join(sysroot, "bin", "rustc.exe")
        if os.path.isfile(cand):
            return cand
    except subprocess.CalledProcessError:
        pass
    return "rustc"


RUSTC = _real_rustc()


def regex_syntax():
    c = sorted(glob.glob(os.path.expanduser("~/.cargo/registry/src/*/regex-syntax-0.8.*")))
    return os.path.join(c[-1], "src/lib.rs") if c else None


def latest(name, major="[0-9]"):
    c = glob.glob(os.path.expanduser(f"~/.cargo/registry/src/*/{name}-{major}*"))
    key = lambda p: [int(x) if x.isdigit() else x for x in p.rsplit("-", 1)[1].replace("+", ".").split(".")]
    return max(c, key=key) if c else None


def _ensure_dep(deps, env, crate, src, ed, *extra):
    if not os.path.exists(os.path.join(deps, f"lib{crate}.rlib")):
        subprocess.run([RUSTC, "-O", "--crate-name", crate, "--crate-type", "rlib", "--edition", ed,
                        "--cap-lints", "allow", "--out-dir", deps, "-L", deps, *extra, src + "/src/lib.rs"],
                       env=env, check=True, capture_output=True)


def syn_args():
    """rustc args for syn, prebuilding its deps with stock rustc."""
    syn = latest("syn", "2.")
    pm, q, ui = (latest(n) for n in ("proc-macro2", "quote", "unicode-ident"))
    if not all((syn, pm, q, ui)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "unicode_ident", ui, "2018")
    _ensure_dep(deps, env, "proc_macro2", pm, "2021", "--cfg", 'feature="proc-macro"',
                "--extern", f"unicode_ident={deps}/libunicode_ident.rlib")
    _ensure_dep(deps, env, "quote", q, "2018", "--cfg", 'feature="proc-macro"',
                "--extern", f"proc_macro2={deps}/libproc_macro2.rlib")
    feats = ["derive", "parsing", "printing", "clone-impls", "proc-macro", "full"]
    return [syn + "/src/lib.rs", "--crate-name", "syn", "--crate-type", "rlib", "--edition", "2021",
            "--cap-lints", "allow", "-L", deps,
            "--extern", f"proc_macro2={deps}/libproc_macro2.rlib", "--extern", f"quote={deps}/libquote.rlib",
            "--extern", f"unicode_ident={deps}/libunicode_ident.rlib"] + sum(
        (["--cfg", f'feature="{f}"'] for f in feats), [])


def aho_corasick_args():
    """rustc args for aho-corasick 1.1.x (~21 kLOC, sightglass regex dep)."""
    ac, mc = latest("aho-corasick", "1.1."), latest("memchr", "2.")
    if not all((ac, mc)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "memchr", mc, "2021", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    return [ac + "/src/lib.rs", "--crate-name", "aho_corasick", "--crate-type", "rlib", "--edition", "2021",
            "--cap-lints", "allow", "--cfg", 'feature="std"', "--cfg", 'feature="perf-literal"',
            "--extern", f"memchr={deps}/libmemchr.rlib"]


def regex_automata_args():
    """rustc args for regex-automata 0.4.x (~66 kLOC, sightglass regex core engine)."""
    ra, mc, ac, rs = (latest("regex-automata", "0.4."), latest("memchr", "2."),
                      latest("aho-corasick", "1.1."), latest("regex-syntax", "0.8."))
    if not all((ra, mc, ac, rs)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "memchr", mc, "2021", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    _ensure_dep(deps, env, "aho_corasick", ac, "2021", "--cfg", 'feature="std"', "--cfg", 'feature="perf-literal"',
                "--extern", f"memchr={deps}/libmemchr.rlib")
    _ensure_dep(deps, env, "regex_syntax", rs, "2021", "--cfg", 'feature="std"', "--cfg", 'feature="unicode"')
    feats = ["std", "alloc", "syntax", "perf", "perf-literal", "perf-inline", "unicode",
             "meta", "nfa", "nfa-pikevm", "nfa-backtrack", "nfa-thompson",
             "dfa", "dfa-build", "dfa-search", "dfa-onepass", "hybrid"]
    return [ra + "/src/lib.rs", "--crate-name", "regex_automata", "--crate-type", "rlib", "--edition", "2021",
            "--cap-lints", "allow",
            "--extern", f"memchr={deps}/libmemchr.rlib",
            "--extern", f"aho_corasick={deps}/libaho_corasick.rlib",
            "--extern", f"regex_syntax={deps}/libregex_syntax.rlib"] + sum(
        (["--cfg", f'feature="{f}"'] for f in feats), [])


def gimli_args():
    """rustc args for gimli 0.33.x (~55 kLOC, DWARF reader, zero external deps)."""
    g = latest("gimli", "0.33.")
    if not g:
        return None
    return [g + "/src/lib.rs", "--crate-name", "gimli", "--crate-type", "rlib", "--edition", "2024",
            "--cap-lints", "allow", "--cfg", 'feature="read-core"', "--cfg", 'feature="read"',
            "--cfg", 'feature="std"']


def inputs(v1=False):
    k = os.path.join(ROOT, "bench/wasm/lib.rs")
    out = {
        "kernels": [k, "--crate-type", "rlib", "--edition", "2021"],
        "kernels-wasm": [k, "--crate-type", "rlib", "--edition", "2021",
                         "--target", "wasm32-unknown-unknown", "--emit", "obj"],
    }
    rs = regex_syntax()
    if rs:
        out["regex-syntax"] = [rs, "--crate-type", "rlib", "--edition", "2021",
                               "--cfg", 'feature="std"', "--cap-lints", "allow"]
        out["regex-wasm"] = out["regex-syntax"] + ["--target", "wasm32-unknown-unknown", "--emit", "obj"]
    sa = syn_args()
    if sa:
        out["syn"] = sa
    if not v1:
        for name, fn in (("aho-corasick", aho_corasick_args),
                         ("regex-automata", regex_automata_args),
                         ("gimli", gimli_args)):
            args = fn()
            if args:
                out[name] = args
    return out


def _peak_rss_win(p):
    """PeakWorkingSetSize (bytes) of an exited child, Windows."""
    import ctypes
    fields = ["cb", "PageFaultCount", "PeakWorkingSetSize", "WorkingSetSize",
              "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
              "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
              "PagefileUsage", "PeakPagefileUsage"]

    class PMC(ctypes.Structure):
        _fields_ = [(n, ctypes.c_ulong if n in ("cb", "PageFaultCount") else ctypes.c_size_t)
                    for n in fields]

    c = PMC(cb=ctypes.sizeof(PMC))
    for dll, fn in (("psapi", "GetProcessMemoryInfo"), ("kernel32", "K32GetProcessMemoryInfo")):
        try:
            ok = getattr(ctypes.windll, dll).__getattr__(fn)(p._handle, ctypes.byref(c), c.cb)
        except AttributeError:
            continue
        return c.PeakWorkingSetSize if ok else None
    return None


def time_one(args, backend, tmp):
    cmd = [RUSTC, "-O", "--out-dir", tmp] + args
    if backend:
        cmd.append(f"-Zcodegen-backend={backend}")
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, RUSTC_ICE=os.path.join(ROOT, "target/ices"))
    t = time.time()
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    err = p.stderr.read()
    if os.name == "nt":
        # No wait4. stderr EOF means the child is gone; query its handle
        # for the peak BEFORE wait() — _cleanup() would close it.
        rss = _peak_rss_win(p)
        p.wait()
    else:
        # `wait4` gives this child's own peak RSS (KiB on Linux, bytes on
        # macOS); `communicate` would reap it and lose the rusage.
        _, status, ru = os.wait4(p.pid, 0)
        p.returncode = os.waitstatus_to_exitcode(status)
        rss = ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
    dt = time.time() - t
    if p.returncode != 0:
        return None, None, None, err[-800:]
    # Machine-code bytes: the text sections of every object written (an
    # rlib's members included). Whole-file size would count LLVM's
    # embedded bitcode and both sides' metadata.
    size = text_bytes([os.path.join(tmp, f) for f in os.listdir(tmp)])
    return dt, rss, size, ""


def _llvm_tool(name):
    """llvm-tools lives in the toolchain's rustlib bin, not on PATH."""
    exe = shutil.which(name)
    if exe:
        return exe
    try:
        env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], env=env, text=True).strip()
        v = subprocess.check_output(["rustc", "-vV"], env=env, text=True)
        host = next(l.split()[-1] for l in v.splitlines() if l.startswith("host:"))
        for cand in (os.path.join(sysroot, "lib", "rustlib", host, "bin", name + e)
                     for e in (".exe", "")):
            if os.path.isfile(cand):
                return cand
    except (subprocess.CalledProcessError, StopIteration):
        pass
    return "/opt/homebrew/opt/llvm/bin/" + name


LLVM_SIZE = _llvm_tool("llvm-size")


def text_bytes(paths):
    """Sum of `.text`/`__text`/wasm `CODE` section sizes across `paths`
    (archives too)."""
    tot = 0
    for p in paths:
        r = subprocess.run([LLVM_SIZE, "-A", p], capture_output=True, text=True)
        for line in r.stdout.splitlines():
            f = line.split()
            # MSVC COFF puts functions in `.text$mn` COMDAT sections.
            if len(f) >= 2 and f[0].startswith((".text", "__text", "CODE")) and f[1].isdigit():
                tot += int(f[1])
    return tot or None


def _llvm_cache_key(schema, name, args):
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    rv = subprocess.check_output([RUSTC, "-vV"], env=env, text=True).strip()
    h = hashlib.sha256()
    for part in (schema, name, rv, "\0".join(args)):
        h.update(part.encode("utf-8", "replace"))
        h.update(b"\x00")
    return h.hexdigest()[:16]


def _load_llvm_cache(path):
    if not path or not os.path.isfile(path):
        return {}
    try:
        return json.load(open(path))
    except (OSError, ValueError):
        return {}


def _save_llvm_cache(path, data):
    if not path:
        return
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(data, f, indent=1)
    os.replace(tmp, path)


# r[impl verify.perf.ctime]
def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--debug-dylib", action="store_true")
    ap.add_argument("--only", default="")
    ap.add_argument("--v1", action="store_true", help="only the original 5 inputs (ctime-v1)")
    ap.add_argument("--json", default=os.path.join(ROOT, "target/parity/ctime.json"))
    ap.add_argument("--llvm-cache", default="", help="save/reuse keyed stock-LLVM baselines (bytes exact; timing/RSS from saved session)")
    ap.add_argument("--refresh-llvm", action="store_true", help="ignore existing --llvm-cache entries and overwrite them")
    a = ap.parse_args()
    prof = "debug" if a.debug_dylib else "release"
    subprocess.run(["cargo", "build", "-q"] + ([] if a.debug_dylib else ["--release"]), cwd=ROOT, check=True)
    backend = os.path.join(ROOT, f"target/{prof}/{LIB}rustc_codegen_pliron.{SO}")
    only = set(filter(None, a.only.split(",")))
    schema = "ctime-v1" if a.v1 else "ctime-v2"
    lcache = _load_llvm_cache(a.llvm_cache) if a.llvm_cache else {}
    lcache_dirty = False
    if a.llvm_cache:
        print(f"[llvm-cache: {a.llvm_cache} — llvm_bytes exact; wall/RSS from saved session when reused]", flush=True)
    rows = []
    print(f"{'input':<14} {'LLVM':>9} {'pliron':>9} {'ratio':>7}   ({schema}, {prof} dylib, median of {a.runs}; peak RSS and output size go to the JSON)")
    for name, args in inputs(v1=a.v1).items():
        if only and name not in only:
            continue
        res, rss, size = {}, {}, {}
        ckey = _llvm_cache_key(schema, name, args) if a.llvm_cache else ""
        reused = False
        for side, be in (("llvm", None), ("pliron", backend)):
            if side == "llvm" and a.llvm_cache and not a.refresh_llvm and ckey in lcache:
                ent = lcache[ckey]
                res["llvm"], rss["llvm"], size["llvm"] = ent.get("s"), ent.get("rss"), ent.get("bytes")
                reused = True
                continue
            ts, rs = [], []
            for _ in range(a.runs):
                with tempfile.TemporaryDirectory() as tmp:
                    dt, mem, sz, err = time_one(args, be, tmp)
                if dt is None:
                    print(f"{name}: {side} failed:\n{err}", file=sys.stderr)
                    break
                ts.append(dt)
                rs.append(mem)
                size[side] = sz
            ok = len(ts) == a.runs
            res[side] = statistics.median(ts) if ok else None
            rss[side] = statistics.median(rs) if ok else None
            if side == "llvm" and ok and a.llvm_cache:
                lcache[ckey] = {"input": name, "s": res["llvm"], "rss": rss["llvm"], "bytes": size.get("llvm"), "when": int(time.time()), "runs": a.runs}
                lcache_dirty = True
        ratio = res["pliron"] / res["llvm"] if res["llvm"] and res["pliron"] else None
        q = lambda d: d["pliron"] / d["llvm"] if d.get("llvm") and d.get("pliron") else None
        rows.append({"input": name, "llvm_s": res["llvm"], "pliron_s": res["pliron"], "ratio": ratio,
                     "llvm_rss": rss.get("llvm"), "pliron_rss": rss.get("pliron"), "rss_ratio": q(rss),
                     "llvm_bytes": size.get("llvm"), "pliron_bytes": size.get("pliron"), "size_ratio": q(size),
                     "llvm_cached": reused})
        f = lambda s: f"{s * 1000:8.0f}ms" if s else "   failed"
        tag = " (llvm cached)" if reused else ""
        print((f"{name:<14} {f(res['llvm'])} {f(res['pliron'])} {ratio:6.2f}x{tag}" if ratio else
               f"{name:<14} {f(res['llvm'])} {f(res['pliron'])}       -{tag}"), flush=True)
    if lcache_dirty:
        _save_llvm_cache(a.llvm_cache, lcache)
    os.makedirs(os.path.dirname(a.json), exist_ok=True)
    rev = subprocess.run(SH + ["harness/src-rev.sh"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    json.dump({"schema": schema, "rev": rev, "profile": prof, "runs": a.runs, "rows": rows, "when": int(time.time())},
              open(a.json, "w"), indent=1)


if __name__ == "__main__":
    main()
