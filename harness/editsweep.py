#!/usr/bin/env -S python3 -I
"""Edit sweep: does a warm rebuild after a one-line edit come out right, and
how fast? The proof of the CGU tier (`PLIRON_CGUCACHE`, src/cgucache.rs)
and of any other rebuild cache.

  harness/editsweep.py [--crate rg] [--n 6] [--seed 1] [--backend SO]
                       [--no-ref] [--check] [--stock] [--same-line] [--out DIR]
                       [K=V ...]
                       [-- RUSTC ARGS]

The crate is a `harness/census/capture.py` capture (`capture.py setup
CRATE` first; ripgrep's `rg` is the default). The sweep picks `--n`
functions of the crate's own source by seed (one-line signatures that
open a body: `fn name(..) .. {`, not `const fn`, not inside a macro) and
for each:

  1. inserts `::std::hint::black_box(<k>u32);` as the body's first
     statement (a real code change in a representative place: it changes
     that function's IR and nothing else at the source level). The new line
     moves every later line of the file, so each panic `Location` below it
     changes too (a real change of the objects, in every CGU that holds such
     code); `--same-line` appends the statement to the signature's line
     instead, which isolates the function,
  2. builds the crate warm: the backend under test, `K=V` settings
     (default `PLIRON_CGUCACHE=1`), the sweep's cache (filled by a cold
     build of the unedited crate first, and kept across edits, as a
     developer's would be), with `PLIRON_TRACE=pliron::cgucache` to count
     what the tier replayed,
  3. builds the same edited source cold with the tiers off
     (`PLIRON_CGUCACHE`, `PLIRON_CODECACHE` dropped from the settings) and a
     fresh step cache (unless `--no-ref`): the reference the warm objects
     must equal,
  4. with `--check`, builds it warm again under `PLIRON_CGUCACHE_CHECK=1`
     (every hit recomputed and compared; a difference panics),
  5. restores the file.

It prints one row per edit (instructions retired by the warm build, CGU
hits and misses, whether the objects equal the reference) and a summary;
a mismatch exits 1. `--stock` also times stock rustc on the unedited crate
for the ratio. Arguments after `--` go to rustc (default `-Cdebuginfo=0`:
the tier does not take `-g` builds yet). Keep cargo's `--emit`: with
`--emit=obj` rustc makes one CGU, so the sweep would measure the chunked
serial path (`PLIRON_CHUNK`) instead of a cargo build's CGU pool. Logs and
outputs of mismatching edits are kept under `--out` (default
`target/editsweep/<crate>`).

A crate whose source lies under `~/.cargo` (a registry crate: `syn`) is
edited in a private copy under `--out`, never in place.
"""
import fcntl, json, os, random, re, shutil, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "harness", "census"))
import capture as cap  # noqa: E402

FN = re.compile(r"^(\s*)(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?(extern\s+\"[^\"]*\"\s+)?fn\s+\w+.*\{\s*$")


def candidates(root_dir, seed, n):
    """Seeded (file, line index, indent) picks of one-line fn openers."""
    out = []
    for dp, _, fs in sorted(os.walk(root_dir)):
        for f in sorted(fs):
            if not f.endswith(".rs"):
                continue
            p = os.path.join(dp, f)
            lines = open(p, encoding="utf-8").read().split("\n")
            depth_macro = False
            for i, line in enumerate(lines):
                if "macro_rules!" in line:
                    depth_macro = True
                if depth_macro and line.startswith("}"):
                    depth_macro = False
                    continue
                prev = lines[i - 1] if i else ""
                if depth_macro or "const fn" in line or "$" in line or "test" in prev:
                    continue
                m = FN.match(line)
                if m and "where" not in line:
                    out.append((p, i, m.group(1)))
    rnd = random.Random(seed)
    rnd.shuffle(out)
    # Spread over files: every file's first pick before any file's second.
    seen = {}
    ranked = []
    for c in out:
        seen[c[0]] = seen.get(c[0], 0) + 1
        ranked.append((seen[c[0]], c))
    ranked.sort(key=lambda t: t[0])
    return [c for _, c in ranked[:n]]


def stats(log):
    try:
        for line in open(log, errors="replace"):
            if "cgucache hitsA=" in line:
                return line[line.index("cgucache hitsA="):].strip()
    except OSError:
        pass
    return "-"


def main():
    args = sys.argv[1:]
    crate, n, seed, backend, ref, check, stock, out = "rg", 6, 1, cap.default_backend(), True, False, False, None
    same_line = False
    kv, extra = {}, ["-Cdebuginfo=0"]
    if "--" in args:
        i = args.index("--")
        args, extra = args[:i], args[i + 1:]
    it = iter(args)
    for a in it:
        if a == "--crate":
            crate = next(it)
        elif a == "--n":
            n = int(next(it))
        elif a == "--seed":
            seed = int(next(it))
        elif a == "--backend":
            backend = os.path.abspath(next(it))
        elif a == "--no-ref":
            ref = False
        elif a == "--check":
            check = True
        elif a == "--stock":
            stock = True
        elif a == "--same-line":
            same_line = True
        elif a == "--out":
            out = os.path.abspath(next(it))
        elif "=" in a and not a.startswith("-"):
            k, v = a.split("=", 1)
            kv[k] = v
        else:
            sys.exit(f"unknown argument {a}\n{__doc__}")
    if backend is None:
        sys.exit("no release backend: cargo build --release, or --backend SO")
    kv.setdefault("PLIRON_CGUCACHE", "1")
    kv["PLIRON_TRACE"] = "pliron::cgucache"
    # The reference: the same settings but the cache's own.
    refkv = {k: v for k, v in kv.items() if k not in ("PLIRON_CGUCACHE", "PLIRON_CODECACHE", "PLIRON_TRACE")}
    c = cap.load(crate)
    # Two sweeps (or any other editor) on one source tree corrupt each other:
    # a restore can write the other's edit back. One sweep per crate.
    os.makedirs(os.path.join(ROOT, "target", "editsweep"), exist_ok=True)
    lock = open(os.path.join(ROOT, "target", "editsweep", f".{crate}.lock"), "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        sys.exit(f"another editsweep of {crate} is running")
    src = next(a for a in c["argv"] if a.endswith(".rs"))
    root_dir = os.path.dirname(os.path.join(c["cwd"], src))
    out = out or os.path.join(ROOT, "target", "editsweep", crate)
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    cache = os.path.join(out, "cache")
    if os.path.realpath(root_dir).startswith(os.path.realpath(os.path.expanduser("~/.cargo"))):
        # Never edit a shared registry tree: copy the package and point the
        # captured command line at the copy.
        pkg = os.path.dirname(root_dir) if os.path.basename(root_dir) == "src" else root_dir
        priv = os.path.join(out, "src", os.path.basename(pkg))
        shutil.copytree(pkg, priv)
        old = os.path.join(c["cwd"], src)
        c = dict(c, argv=[os.path.join(priv, os.path.relpath(old, pkg)) if a == src else a
                          for a in c["argv"]])
        src = next(a for a in c["argv"] if a.endswith(".rs"))
        root_dir = os.path.dirname(src)
        cap.load = lambda name, c=c: c
    picks = candidates(root_dir, seed, n)
    print(f"editsweep {crate}: {len(picks)} edits from {root_dir}, seed {seed}, "
          f"{' '.join(f'{k}={v}' for k, v in kv.items())}", flush=True)
    if stock:
        r = cap.measure(crate, "stock", {}, extra=extra)
        print(f"stock: {r.get('insn', r.get('insn_u', 0)) / 1e9:.2f}G", flush=True)
    insn = lambda r: r.get("insn", r.get("insn_u", 0)) / 1e9
    log = os.path.join(out, "base.log")
    r = cap.measure(crate, backend, kv, extra=extra, keep_cache=cache, keep_log=log)
    print(f"base cold: {insn(r):.2f}G {stats(log)} hash {r['hash']}", flush=True)
    base_hash = r["hash"]
    r = cap.measure(crate, backend, kv, extra=extra, keep_cache=cache, keep_log=log)
    print(f"base warm: {insn(r):.2f}G {stats(log)} hash {r['hash']}"
          + ("" if r["hash"] == base_hash else "  MISMATCH vs cold"), flush=True)
    bad = r["hash"] != base_hash
    rows = []
    for k, (path, i, indent) in enumerate(picks, 1):
        text = open(path, encoding="utf-8").read()
        lines = text.split("\n")
        name = re.search(r"fn\s+(\w+)", lines[i]).group(1)
        rel = os.path.relpath(path, c["cwd"])
        if same_line:
            lines[i] += f" ::std::hint::black_box({1000 + k}u32);"
        else:
            lines.insert(i + 1, f"{indent}    ::std::hint::black_box({1000 + k}u32);")
        try:
            with open(path, "w", encoding="utf-8") as f:
                f.write("\n".join(lines))
            wlog = os.path.join(out, f"e{k}.warm.log")
            w = cap.measure(crate, backend, kv, extra=extra, keep_cache=cache, keep_log=wlog)
            row = {"edit": f"{rel}:{i + 1} {name}", "warm_G": round(insn(w), 2), "rc": w["rc"],
                   "tier": stats(wlog), "hash": w["hash"]}
            if ref:
                rr = cap.measure(crate, backend, refkv, extra=extra)
                row["ref"] = rr["hash"]
                row["same"] = rr["hash"] == w["hash"]
            if check:
                clog = os.path.join(out, f"e{k}.check.log")
                ck = cap.measure(crate, backend, dict(kv, PLIRON_CGUCACHE_CHECK="1"), extra=extra,
                                 keep_cache=cache, keep_log=clog)
                row["check"] = "ok" if ck["rc"] == 0 and ck["hash"] == w["hash"] else f"FAIL rc={ck['rc']}"
        finally:
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)
        ok = w["rc"] == 0 and row.get("same", True) and row.get("check", "ok") == "ok"
        bad |= not ok
        rows.append(row)
        print(json.dumps(row), flush=True)
    warm = [r["warm_G"] for r in rows if r["rc"] == 0]
    if warm:
        warm.sort()
        print(f"summary: {len(rows)} edits, warm median {warm[len(warm) // 2]:.2f}G "
              f"(min {warm[0]:.2f}, max {warm[-1]:.2f}), "
              f"{'all objects equal the cold reference' if not bad else 'MISMATCH'}", flush=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
