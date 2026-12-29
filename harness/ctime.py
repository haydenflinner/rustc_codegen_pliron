#!/usr/bin/env -S python3 -I
# r[verify verify.perf.ctime]
"""Compile-time parity: stock rustc (LLVM) vs the pliron backend on fixed inputs.

Usage: harness/ctime.py [--runs N] [--debug-dylib] [--dylib PATH] [--only a,b]
                        [--v1|--v2|--v3] [--llvm-only] [--no-interleave] [--json OUT]

Schema `ctime-v3` (default; `--v2` runs the 8-input fast sweep, `--v1` the original 5):
  v1 (5 inputs):
    kernels         bench/wasm/lib.rs (the 16 bench kernels, ~4 kLOC) -> native rlib
    kernels-wasm    same, --target wasm32-unknown-unknown --emit obj
    regex-syntax    regex-syntax 0.8.x lib from ~/.cargo/registry (~40 kLOC) -> native rlib
    regex-wasm      same, --target wasm32-unknown-unknown --emit obj (one CGU)
    syn             syn 2.x (default features + full, ~50 kLOC) -> native rlib; its
                    deps (proc-macro2, quote, unicode-ident) are prebuilt once with
                    stock rustc into target/ctime-deps. Deep recursive AST types.
  v2 (+3 inputs = 8):
    aho-corasick    aho-corasick 1.1.x (~21 kLOC, sightglass regex dep) -> native rlib
    regex-automata  regex-automata 0.4.x (~66 kLOC, sightglass regex core engine) -> native rlib
    gimli           gimli 0.33.x (~55 kLOC, DWARF reader, read+std, zero deps, ed 2024) -> native rlib
  v3 (+6 inputs = 14):
    serde-derive    serde_derive 1.0.228 (~9 kLOC, proc-macro dylib, quote!/AST codegen; reuses syn 2.x)
    serde-json      serde_json 1.0.x (~19 kLOC, serialization end-to-end, visitor/ser/de, float fmt/parse)
    miniz-oxide     miniz_oxide 0.9.x (~7 kLOC, compression deflate/inflate hot loops, Huffman tables)
    num-bigint      num-bigint 0.5.x (~11 kLOC, wide-integer mul/div/mod/pow, carry chains)
    unicode-norm    unicode-normalization 0.1.x (~25 kLOC, large static unicode tables, binary search)
    futures-util    futures-util 0.3.x (~26 kLOC, async Pin/Poll combinator state machines)
Every source version is pinned (`PINS`, since 2026-12-21; `CTIME_PIN=name=ver,..`
overrides, `CTIME_PIN=none` takes the newest in the registry as before).
All at -O, default codegen units. Median of --runs (default 3) interleaved rounds
(round order flips LLVM/pliron every round to average drift).

The backend is the release dylib (`cargo build --release`, built first):
the debug dylib's O1 pass code inflates compile time ~1.3x and would
make every ratio look worse than it is. --debug-dylib measures it anyway,
and --dylib PATH reuses a prebuilt dylib without running cargo build.

Results print as a table and go to target/parity/ctime.json, which also
records each side's peak RSS (median, from `wait4`), machine-code bytes
(text sections of every object written, via `llvm-size`), per-round timings,
min/spread noise stats, and subset geomeans (`v1`, `v2`, `v3`) so history
stays directly comparable across schema versions. Where the time goes inside
one compile: rerun the pliron side with PLIRON_TIMING=1 (per-step wall,
sorted) or `samply record`; for the CLIF pipeline alone,
`clif-check bench target/corpus/std` (no rustc). See docs/PARITY.md.
"""
import argparse, glob, hashlib, json, math, os, re, shutil, statistics, subprocess, sys, tarfile, tempfile, time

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
    # The standalone input (`regex-syntax`, `regex-wasm`). Until 2026-12-21
    # this took the *string*-sorted last `regex-syntax-0.8.*`, so 0.8.9 won
    # over 0.8.10 and 0.8.11 whenever it was in the registry; it is pinned
    # now (`PINS`). `REGEX_SYNTAX_SA` is its own key so that the input and
    # regex-automata's regex-syntax dependency can differ, as they did.
    p = _ensure_src("regex-syntax", _pins()["REGEX_SYNTAX_SA"]) if "REGEX_SYNTAX_SA" in _pins() else latest("regex-syntax", "0.8.")
    return os.path.join(p, "src/lib.rs") if p else None


# Exact source versions of the inputs (`ctime-v3`). Before 2026-12-21 every
# input was "the newest matching version in ~/.cargo/registry/src", so a
# registry refill (another build resolving newer crates) changed the card's
# inputs under it: at 18:10 that day serde-json's LLVM bytes went from
# 60,048 to 54,356 and regex-syntax's from 218,052 to 222,644 with no
# backend change. The table pins what reproduces the card measured before
# that (`docs/history/2026-12-21-pgo-size-scoping.md`). A pinned version
# missing from the registry's `src` is extracted from its `cache/*.crate`;
# `cargo fetch` a scratch manifest if the `.crate` is gone too.
# `CTIME_PIN=name=ver,..` overrides entries; `CTIME_PIN=none` restores
# newest-in-registry.
PINS = {
    # inputs
    "REGEX_SYNTAX_SA": "0.8.9",  # regex-syntax / regex-wasm (see regex_syntax())
    "syn": "2.0.119",
    "aho-corasick": "1.1.5",
    "regex-automata": "0.4.19",
    "gimli": "0.33.0",
    "serde_json": "1.0.157",
    "miniz_oxide": "0.9.1",
    "num-bigint": "0.5.1",
    "unicode-normalization": "0.1.25",
    "futures-util": "0.3.34",
    # dependencies (prebuilt with stock rustc into target/ctime-deps)
    "regex-syntax": "0.8.12",
    "memchr": "2.8.4",
    "proc-macro2": "1.0.107",
    "quote": "1.0.47",
    "unicode-ident": "1.0.27",
    "serde_core": "1.0.230",
    "itoa": "1.0.19",
    "zmij": "1.0.23",
    "adler2": "2.0.1",
    "num-integer": "0.1.47",
    "num-traits": "0.2.19",
    "tinyvec": "1.13.3",
    "futures-core": "0.3.34",
    "futures-task": "0.3.34",
    "slab": "0.4.12",
    "pin-project-lite": "0.2.19",
    "pin-utils": "0.1.0",
}


def _pins():
    env = os.environ.get("CTIME_PIN", "")
    if env == "none":
        return {}
    pins = dict(PINS)
    for kv in filter(None, env.split(",")):
        k, _, v = kv.partition("=")
        pins[k] = v
    return pins


def _ensure_src(name, ver):
    """`~/.cargo/registry/src/*/name-ver`, extracted from the cache if needed."""
    p = find_ver(name, ver)
    if p:
        return p
    for crate in glob.glob(os.path.expanduser(f"~/.cargo/registry/cache/*/{name}-{ver}.crate")):
        dst = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(crate))), "src",
                           os.path.basename(os.path.dirname(crate)))
        os.makedirs(dst, exist_ok=True)
        with tarfile.open(crate, "r:gz") as tf:
            tf.extractall(dst)
        return find_ver(name, ver)
    print(f"ctime: pinned {name}-{ver} is not in ~/.cargo/registry (run with --fetch)", file=sys.stderr)
    return None


def fetch_pinned():
    """Ensure every pinned ctime-v3 crate + dependency exists in ~/.cargo/registry."""
    want = [("serde_derive", "1.0.228")]
    for k, v in _pins().items():
        want.append(("regex-syntax" if k == "REGEX_SYNTAX_SA" else k, v))
    missing = [
        (name, ver) for name, ver in want
        if not find_ver(name, ver)
        and not glob.glob(os.path.expanduser(f"~/.cargo/registry/cache/*/{name}-{ver}.crate"))
    ]
    if not missing:
        print(f"ctime --fetch: all {len(want)} pinned crates already in ~/.cargo/registry", flush=True)
        return
    print(f"ctime --fetch: fetching {len(missing)}/{len(want)} missing pinned crates...", flush=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, CARGO_TERM_COLOR="never")
    for name, ver in missing:
        with tempfile.TemporaryDirectory() as td:
            os.makedirs(os.path.join(td, "src"), exist_ok=True)
            open(os.path.join(td, "src/lib.rs"), "w").write("")
            open(os.path.join(td, "Cargo.toml"), "w").write(
                f'[package]\nname = "ctime-fetch"\nversion = "0.0.0"\nedition = "2021"\n\n'
                f'[dependencies]\n{name} = {{ version = "={ver}", default-features = false }}\n'
            )
            r = subprocess.run(["cargo", "fetch"], cwd=td, env=env, capture_output=True, text=True)
            if r.returncode != 0:
                print(f"ctime --fetch: failed {name}={ver}:\n{r.stderr[-400:]}", file=sys.stderr)
            else:
                _ensure_src(name, ver)
    print("ctime --fetch: done", flush=True)


def latest(name, major="[0-9]"):
    ver = _pins().get(name)
    if ver:
        return _ensure_src(name, ver)
    pat = re.compile(rf"^{re.escape(name)}-{re.escape(major) if major != '[0-9]' else r'\d'}.*")
    c = [p for p in glob.glob(os.path.expanduser(f"~/.cargo/registry/src/*/{name}-*"))
         if os.path.isdir(p) and pat.match(os.path.basename(p))]
    # Guard against prefix collisions like `unicode-normalization-alignments-*`
    # when asking for `unicode-normalization`.
    c = [p for p in c if re.fullmatch(rf"{re.escape(name)}-\d[0-9A-Za-z._+-]*", os.path.basename(p))]
    key = lambda p: [int(x) if x.isdigit() else x for x in p.rsplit("-", 1)[1].replace("+", ".").split(".")]
    return max(c, key=key) if c else None


def find_ver(name, ver):
    c = [p for p in glob.glob(os.path.expanduser(f"~/.cargo/registry/src/*/{name}-{ver}"))
         if os.path.isdir(p)]
    return c[0] if c else None


def _ensure_dep(deps, env, crate, src, ed, *extra, xenv=None):
    # Rebuilt when its source changes: the rlib alone was kept forever, so a
    # worktree's deps were whatever was newest when it first ran ctime.py.
    stamp = os.path.join(deps, f"lib{crate}.src")
    have = open(stamp).read() if os.path.exists(stamp) else None
    if have != src or not os.path.exists(os.path.join(deps, f"lib{crate}.rlib")):
        e = dict(env, **(xenv or {}))
        subprocess.run([RUSTC, "-O", "--crate-name", crate, "--crate-type", "rlib", "--edition", ed,
                        "--cap-lints", "allow", "--out-dir", deps, "-L", deps, *extra, src + "/src/lib.rs"],
                       env=e, check=True, capture_output=True)
        open(stamp, "w").write(src)


def _write_serde_private(out_dir, patch, crate=None):
    os.makedirs(out_dir, exist_ok=True)
    p = os.path.join(out_dir, "private.rs")
    body = (f'#[doc(hidden)]\npub mod __private{patch} {{\n'
            f'    #[allow(unused_imports)]\n    #[doc(hidden)]\n'
            f'    pub use crate::private::*;\n}}\n')
    if not os.path.exists(p) or open(p).read() != body:
        open(p, "w").write(body)
    if crate:
        pt = os.path.join(out_dir, "private_test.rs")
        tbody = f'#[allow(unused_imports)]\nuse {crate}::__private{patch} as private_test;\n'
        if not os.path.exists(pt) or open(pt).read() != tbody:
            open(pt, "w").write(tbody)


# Per-input extra environment variables (build-script / Cargo pkg vars) set
# during time_one(). Populated lazily by the *_args() helpers.
_INPUT_ENV = {}
V1_INPUTS = ("kernels", "kernels-wasm", "regex-syntax", "regex-wasm", "syn")
V2_INPUTS = V1_INPUTS + ("aho-corasick", "regex-automata", "gimli")
V3_INPUTS = V2_INPUTS + ("serde-derive", "serde-json", "miniz-oxide", "num-bigint", "unicode-norm", "futures-util")
SHAPES = {
    "kernels": "microkernels-native",
    "kernels-wasm": "microkernels-wasm",
    "regex-syntax": "parser-ast",
    "regex-wasm": "parser-ast-wasm",
    "syn": "recursive-ast",
    "aho-corasick": "dfa-tables",
    "regex-automata": "state-machine-generics",
    "gimli": "enum-switch-reader",
    "serde-derive": "proc-macro-codegen",
    "serde-json": "serialization-e2e",
    "miniz-oxide": "compression-loops",
    "num-bigint": "bigint-compute",
    "unicode-norm": "unicode-static-tables",
    "futures-util": "async-pin-poll",
}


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


def serde_derive_args():
    """rustc args for serde_derive 1.0.228 (~9 kLOC, proc-macro dylib, reuses syn 2.x)."""
    # 1.0.229+ moved to syn 3.x; pin 1.0.228 to stay on the syn 2.x dep in ctime-deps.
    sd = find_ver("serde_derive", "1.0.228")
    syn = latest("syn", "2.")
    pm, q, ui = (latest(n) for n in ("proc-macro2", "quote", "unicode-ident"))
    if not all((sd, syn, pm, q, ui)):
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
    _ensure_dep(deps, env, "syn", syn, "2021",
                "--extern", f"proc_macro2={deps}/libproc_macro2.rlib",
                "--extern", f"quote={deps}/libquote.rlib",
                "--extern", f"unicode_ident={deps}/libunicode_ident.rlib",
                *sum((["--cfg", f'feature="{f}"'] for f in feats), []))
    _INPUT_ENV["serde-derive"] = {
        "CARGO_PKG_VERSION_MAJOR": "1",
        "CARGO_PKG_VERSION_MINOR": "0",
        "CARGO_PKG_VERSION_PATCH": "228",
    }
    return [sd + "/src/lib.rs", "--crate-name", "serde_derive", "--crate-type", "proc-macro",
            "--edition", "2021", "--cap-lints", "allow", "-L", deps,
            "--extern", f"proc_macro2={deps}/libproc_macro2.rlib",
            "--extern", f"quote={deps}/libquote.rlib",
            "--extern", f"syn={deps}/libsyn.rlib"]


def serde_json_args():
    """rustc args for serde_json 1.0.x (~19 kLOC, serialization end-to-end)."""
    sj, sc, mc = latest("serde_json", "1.0."), latest("serde_core", "1.0."), latest("memchr", "2.")
    itoa, zmij = latest("itoa", "1."), latest("zmij", "1.")
    if not all((sj, sc, mc, itoa, zmij)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    sc_patch = sc.rsplit("-", 1)[1].split(".")[2]
    sc_out = os.path.join(deps, "serde_core_out")
    _write_serde_private(sc_out, sc_patch)
    _ensure_dep(deps, env, "memchr", mc, "2021", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    _ensure_dep(deps, env, "serde_core", sc, "2021",
                "--cfg", 'feature="alloc"', "--cfg", 'feature="std"', "--cfg", 'feature="result"',
                xenv={"OUT_DIR": sc_out})
    _ensure_dep(deps, env, "itoa", itoa, "2021")
    _ensure_dep(deps, env, "zmij", zmij, "2021")
    sj_patch = sj.rsplit("-", 1)[1].split(".")[2]
    sj_out = os.path.join(deps, "serde_json_out")
    _write_serde_private(sj_out, sj_patch, crate="serde_json")
    _INPUT_ENV["serde-json"] = {"OUT_DIR": sj_out}
    return [sj + "/src/lib.rs", "--crate-name", "serde_json", "--crate-type", "rlib",
            "--edition", "2021", "--cap-lints", "allow", "-L", deps,
            "--cfg", 'feature="std"', "--cfg", 'feature="alloc"', "--cfg", 'fast_arithmetic="64"',
            "--extern", f"memchr={deps}/libmemchr.rlib",
            "--extern", f"serde_core={deps}/libserde_core.rlib",
            "--extern", f"itoa={deps}/libitoa.rlib",
            "--extern", f"zmij={deps}/libzmij.rlib"]


def miniz_oxide_args():
    """rustc args for miniz_oxide 0.9.x (~7 kLOC, deflate/inflate compression loops)."""
    mz, ad = latest("miniz_oxide", "0.9."), latest("adler2", "2.")
    if not all((mz, ad)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "adler2", ad, "2021")
    return [mz + "/src/lib.rs", "--crate-name", "miniz_oxide", "--crate-type", "rlib",
            "--edition", "2021", "--cap-lints", "allow", "-L", deps,
            "--cfg", 'feature="with-alloc"',
            "--extern", f"adler2={deps}/libadler2.rlib"]


def num_bigint_args():
    """rustc args for num-bigint 0.5.x (~11 kLOC, wide-integer arithmetic)."""
    nb, ni, nt = latest("num-bigint", "0.5."), latest("num-integer", "0.1."), latest("num-traits", "0.2.")
    if not all((nb, ni, nt)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "num_traits", nt, "2021", "--cfg", 'feature="std"', "--cfg", "has_total_cmp")
    _ensure_dep(deps, env, "num_integer", ni, "2018", "--cfg", 'feature="std"',
                "--extern", f"num_traits={deps}/libnum_traits.rlib")
    return [nb + "/src/lib.rs", "--crate-name", "num_bigint", "--crate-type", "rlib",
            "--edition", "2021", "--cap-lints", "allow", "-L", deps,
            "--cfg", 'feature="std"',
            "--extern", f"num_traits={deps}/libnum_traits.rlib",
            "--extern", f"num_integer={deps}/libnum_integer.rlib"]


def unicode_norm_args():
    """rustc args for unicode-normalization 0.1.x (~25 kLOC, large static tables)."""
    un, tv = latest("unicode-normalization", "0.1."), latest("tinyvec", "1.")
    if not all((un, tv)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "tinyvec", tv, "2018", "--cfg", 'feature="alloc"')
    return [un + "/src/lib.rs", "--crate-name", "unicode_normalization", "--crate-type", "rlib",
            "--edition", "2018", "--cap-lints", "allow", "-L", deps,
            "--cfg", 'feature="std"',
            "--extern", f"tinyvec={deps}/libtinyvec.rlib"]


def futures_util_args():
    """rustc args for futures-util 0.3.x (~26 kLOC, async Pin/Poll combinators)."""
    fu = latest("futures-util", "0.3.")
    fc, ft = latest("futures-core", "0.3."), latest("futures-task", "0.3.")
    sl, ppl, pu, mc = latest("slab", "0.4."), latest("pin-project-lite", "0.2."), latest("pin-utils", "0.1."), latest("memchr", "2.")
    if not all((fu, fc, ft, sl, ppl, pu, mc)):
        return None
    deps = os.path.join(ROOT, "target/ctime-deps")
    os.makedirs(deps, exist_ok=True)
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN)
    _ensure_dep(deps, env, "futures_core", fc, "2018", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    _ensure_dep(deps, env, "futures_task", ft, "2018", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    _ensure_dep(deps, env, "slab", sl, "2018", "--cfg", 'feature="std"')
    _ensure_dep(deps, env, "pin_project_lite", ppl, "2018")
    _ensure_dep(deps, env, "pin_utils", pu, "2018")
    _ensure_dep(deps, env, "memchr", mc, "2021", "--cfg", 'feature="alloc"', "--cfg", 'feature="std"')
    return [fu + "/src/lib.rs", "--crate-name", "futures_util", "--crate-type", "rlib",
            "--edition", "2018", "--cap-lints", "allow", "-L", deps,
            "--cfg", 'feature="alloc"', "--cfg", 'feature="std"', "--cfg", 'feature="async-await"',
            "--extern", f"futures_core={deps}/libfutures_core.rlib",
            "--extern", f"futures_task={deps}/libfutures_task.rlib",
            "--extern", f"slab={deps}/libslab.rlib",
            "--extern", f"pin_project_lite={deps}/libpin_project_lite.rlib",
            "--extern", f"pin_utils={deps}/libpin_utils.rlib",
            "--extern", f"memchr={deps}/libmemchr.rlib"]


def inputs(v1=False, v2=False):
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
    if not v1 and not v2:
        for name, fn in (("serde-derive", serde_derive_args),
                         ("serde-json", serde_json_args),
                         ("miniz-oxide", miniz_oxide_args),
                         ("num-bigint", num_bigint_args),
                         ("unicode-norm", unicode_norm_args),
                         ("futures-util", futures_util_args)):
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


def time_one(args, backend, tmp, xenv=None):
    cmd = [RUSTC, "-O", "--out-dir", tmp] + args
    if backend:
        cmd.append(f"-Zcodegen-backend={backend}")
    env = dict(os.environ, RUSTUP_TOOLCHAIN=TOOLCHAIN, RUSTC_ICE=os.path.join(ROOT, "target/ices"), **(xenv or {}))
    # Repeated compiles of one input would replay whole CGUs or whole
    # pipelines from the second on (`PLIRON_CGUCACHE`, `PLIRON_STEPCACHE`):
    # measure the compiler unless asked.
    env.setdefault("PLIRON_CGUCACHE", "0")
    env.setdefault("PLIRON_STEPCACHE", "0")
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


def _geomean(vals):
    vs = [v for v in vals if v and v > 0]
    return math.exp(sum(map(math.log, vs)) / len(vs)) if vs else None


def _spread_pct(vals):
    if not vals:
        return None
    med = statistics.median(vals)
    return (max(vals) - min(vals)) / med * 100.0 if med else None


# r[impl verify.perf.ctime]
def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--debug-dylib", action="store_true")
    ap.add_argument("--dylib", default="", help="use a prebuilt backend dylib instead of running cargo build")
    ap.add_argument("--only", default="")
    tier = ap.add_mutually_exclusive_group()
    tier.add_argument("--v1", action="store_true", help="only the original 5 inputs (ctime-v1)")
    tier.add_argument("--v2", action="store_true", help="the 8-input fast sweep (ctime-v2)")
    tier.add_argument("--v3", action="store_true", help="all 14 inputs (ctime-v3, default)")
    ap.add_argument("--llvm-only", action="store_true", help="measure only stock rustc (LLVM) baselines")
    ap.add_argument("--no-interleave", action="store_true", help="run all LLVM rounds before pliron rounds")
    ap.add_argument("--json", default=os.path.join(ROOT, "target/parity/ctime.json"))
    ap.add_argument("--llvm-cache", default="", help="save/reuse keyed stock-LLVM baselines (bytes exact; timing/RSS from saved session)")
    ap.add_argument("--refresh-llvm", action="store_true", help="ignore existing --llvm-cache entries and overwrite them")
    ap.add_argument("--fetch", action="store_true", help="populate ~/.cargo/registry with any missing pinned ctime-v3 crates first")
    a = ap.parse_args()
    if a.fetch:
        fetch_pinned()
    prof = "custom" if a.dylib else ("debug" if a.debug_dylib else "release")
    backend = None
    if not a.llvm_only:
        if a.dylib:
            backend = os.path.abspath(a.dylib)
            if not os.path.isfile(backend):
                sys.exit(f"no backend dylib at {backend}")
        else:
            subprocess.run(["cargo", "build", "-q"] + ([] if a.debug_dylib else ["--release"]), cwd=ROOT, check=True)
            backend = os.path.join(ROOT, f"target/{prof}/{LIB}rustc_codegen_pliron.{SO}")
    only = set(filter(None, a.only.split(",")))
    schema = "ctime-v1" if a.v1 else ("ctime-v2" if a.v2 else "ctime-v3")
    interleaved = (not a.no_interleave) and (not a.llvm_only)
    sides = [("llvm", None)] if a.llvm_only else [("llvm", None), ("pliron", backend)]
    mode = "LLVM-only" if a.llvm_only else ("interleaved" if interleaved else "sequential")
    lcache = _load_llvm_cache(a.llvm_cache) if a.llvm_cache else {}
    lcache_dirty = False
    if a.llvm_cache:
        print(f"[llvm-cache: {a.llvm_cache} — llvm_bytes exact; wall/RSS from saved session when reused]", flush=True)
    rows = []
    print(f"{'input':<15} {'LLVM':>9} {'pliron':>9} {'ratio':>7} {'RSS':>7} {'size':>7}  ({schema}, {prof}, {mode}, med/{a.runs})")
    inp = inputs(v1=a.v1, v2=a.v2)
    for name, args in inp.items():
        if only and name not in only:
            continue
        xenv = _INPUT_ENV.get(name)
        ckey = _llvm_cache_key(schema, name, args) if a.llvm_cache else ""
        reused = bool(a.llvm_cache and not a.refresh_llvm and ckey in lcache)
        ts = {s: [] for s, _ in sides}
        rs = {s: [] for s, _ in sides}
        size = {}
        failed = set()
        run_sides = [s for s in sides if not (reused and s[0] == "llvm")]
        if interleaved and not reused:
            for r in range(a.runs):
                order = run_sides if r % 2 == 0 else run_sides[::-1]
                for side, be in order:
                    if side in failed:
                        continue
                    with tempfile.TemporaryDirectory() as tmp:
                        dt, mem, sz, err = time_one(args, be, tmp, xenv=xenv)
                    if dt is None:
                        print(f"{name}: {side} failed:\n{err}", file=sys.stderr)
                        failed.add(side)
                        continue
                    ts[side].append(dt)
                    rs[side].append(mem)
                    size[side] = sz
        else:
            for side, be in run_sides:
                for _ in range(a.runs):
                    with tempfile.TemporaryDirectory() as tmp:
                        dt, mem, sz, err = time_one(args, be, tmp, xenv=xenv)
                    if dt is None:
                        print(f"{name}: {side} failed:\n{err}", file=sys.stderr)
                        failed.add(side)
                        break
                    ts[side].append(dt)
                    rs[side].append(mem)
                    size[side] = sz
        res = {s: (statistics.median(ts[s]) if len(ts[s]) == a.runs else None) for s, _ in sides}
        rss = {s: (statistics.median(rs[s]) if len(rs[s]) == a.runs else None) for s, _ in sides}
        if reused:
            ent = lcache[ckey]
            res["llvm"], rss["llvm"], size["llvm"] = ent.get("s"), ent.get("rss"), ent.get("bytes")
        elif a.llvm_cache and res.get("llvm") is not None:
            lcache[ckey] = {"input": name, "s": res["llvm"], "rss": rss["llvm"], "bytes": size.get("llvm"),
                            "when": int(time.time()), "runs": a.runs}
            lcache_dirty = True
        q = lambda d: d["pliron"] / d["llvm"] if d.get("llvm") and d.get("pliron") else None
        ratio = q(res)
        rr = q(rss)
        sr = q(size)
        row = {
            "input": name, "shape": SHAPES.get(name, ""),
            "llvm_s": res.get("llvm"), "pliron_s": res.get("pliron"), "ratio": ratio,
            "llvm_min_s": min(ts["llvm"]) if len(ts["llvm"]) == a.runs else None,
            "pliron_min_s": min(ts["pliron"]) if "pliron" in ts and len(ts["pliron"]) == a.runs else None,
            "llvm_spread_pct": _spread_pct(ts["llvm"]) if len(ts["llvm"]) == a.runs else None,
            "pliron_spread_pct": _spread_pct(ts["pliron"]) if "pliron" in ts and len(ts["pliron"]) == a.runs else None,
            "llvm_ts": ts["llvm"], "pliron_ts": ts.get("pliron", []),
            "llvm_rss": rss.get("llvm"), "pliron_rss": rss.get("pliron"), "rss_ratio": rr,
            "llvm_bytes": size.get("llvm"), "pliron_bytes": size.get("pliron"), "size_ratio": sr,
            "llvm_cached": reused,
        }
        rows.append(row)
        f = lambda s: f"{s * 1000:8.0f}ms" if s else "       -"
        fx = lambda x: f"{x:6.2f}x" if x else "      -"
        tag = " (llvm cached)" if reused else ""
        print(f"{name:<15} {f(res.get('llvm'))} {f(res.get('pliron'))} {fx(ratio)} {fx(rr)} {fx(sr)}{tag}", flush=True)
    if lcache_dirty:
        _save_llvm_cache(a.llvm_cache, lcache)
    subsets = {}
    for label, names in (("v1", V1_INPUTS), ("v2", V2_INPUTS), ("v3", V3_INPUTS)):
        sub = [r for r in rows if r["input"] in names]
        if len(sub) == len(names):
            subsets[label] = {
                "cmp": _geomean([r["ratio"] for r in sub]),
                "mem": _geomean([r["rss_ratio"] for r in sub]),
                "siz": _geomean([r["size_ratio"] for r in sub]),
            }
    gm = {
        "cmp": _geomean([r["ratio"] for r in rows]),
        "mem": _geomean([r["rss_ratio"] for r in rows]),
        "siz": _geomean([r["size_ratio"] for r in rows]),
    }
    if not a.llvm_only and gm["cmp"]:
        print(f"\ngeomean ({schema}, {len(rows)} inputs): CMP {gm['cmp']:.3f}x  MEM {gm['mem']:.3f}x  SIZ {gm['siz']:.3f}x")
        for label in ("v1", "v2"):
            if label in subsets and label != schema.split("-")[1]:
                s = subsets[label]
                print(f"subset  ({label}, {len(V1_INPUTS if label == 'v1' else V2_INPUTS)} inputs): CMP {s['cmp']:.3f}x  MEM {s['mem']:.3f}x  SIZ {s['siz']:.3f}x")
    os.makedirs(os.path.dirname(a.json), exist_ok=True)
    rev = subprocess.run(SH + ["harness/src-rev.sh"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    json.dump({"schema": schema, "rev": rev, "profile": prof, "runs": a.runs,
               "interleaved": interleaved, "llvm_only": a.llvm_only,
               "geomean": gm, "subset_geomeans": subsets,
               "rows": rows, "when": int(time.time())},
              open(a.json, "w"), indent=1)


if __name__ == "__main__":
    main()
