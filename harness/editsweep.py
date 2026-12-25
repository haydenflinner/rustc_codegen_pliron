#!/usr/bin/env -S python3 -I
"""Edit sweep: does a warm rebuild after a one-line edit come out right, and
how fast? The proof of the CGU tier (`PLIRON_CGUCACHE`, src/cgucache.rs)
and of any other rebuild cache.

  harness/editsweep.py [--crate rg] [--n 6] [--seed 1] [--backend SO]
                       [--kinds body,inline,..] [--revert]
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
  5. restores the file; with `--revert`, builds the restored crate warm
     again, which must replay to the unedited build's objects.

`--kinds` (default `body`) names the edits, `--n` of each, every one on a
different function, so different invalidation shapes are covered:

  body      the `black_box` statement above (an IR change in one body),
  inline    `#[inline] ` before the signature (the body becomes available
            to other CGUs: cross-CGU copies and inlining change),
  noinline  `#[inline(never)] ` (the reverse),
  caller    `#[track_caller] ` (a signature change: every caller passes a
            hidden `&Location` argument from then on),
  newfn     a new nested function, called from the body (a new mono item:
            the partitioner sees a new root),
  delstmt   the body's first single-line statement commented out (a
            deletion; the line count stays),
  literal   an `x` put at the start of a string literal in the body (a
            constant changes).

The attribute, `newfn` and `literal` edits keep every line where it was;
`body` moves later lines unless `--same-line`. An edit that does not
compile (`#[track_caller]` on `main`, a deleted statement a later one
needs) shows as `skipped` when the tier-off reference fails too, and as a
failure when only the warm build does.

It prints one row per edit (instructions retired by the warm build, CGU
hits and misses, whether the objects equal the reference) and a summary;
a mismatch exits 1. `--stock` also times stock rustc on the unedited crate
for the ratio. Arguments after `--` go to rustc (default `-Cdebuginfo=0`;
`-Cdebuginfo=1` or `=2` sweeps a `-g` build, compared on macOS by its CGU
objects). Keep cargo's `--emit`: with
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


def body_end(lines, i):
    """Index of the line that closes the body opened on line `i` (braces
    counted outside string and char literals, crudely), or None."""
    depth = 0
    for j in range(i, min(len(lines), i + 400)):
        t = re.sub(r'"(\\.|[^"\\])*"', '""', lines[j])
        t = re.sub(r"'(\\.|[^'\\])'", "''", t).split("//")[0]
        depth += t.count("{") - t.count("}")
        if depth <= 0 and j > i:
            return j
        if depth <= 0 and j == i and "{" in t:
            return None
    return None


def apply_edit(kind, lines, i, indent, tag, same_line):
    """The edited lines for edit `kind` of the function opened on line `i`,
    or None when the function offers no place for it."""
    out = list(lines)
    prev = "\n".join(lines[max(0, i - 3):i])
    if kind == "body":
        if same_line:
            out[i] += f" ::std::hint::black_box({tag}u32);"
        else:
            out.insert(i + 1, f"{indent}    ::std::hint::black_box({tag}u32);")
        return out
    if kind in ("inline", "noinline", "caller"):
        if "#[inline" in prev or "#[track_caller" in prev or "#[no_mangle" in prev or "extern" in lines[i]:
            return None
        if kind == "caller" and (re.search(r"\bfn\s+main\b", lines[i]) or "async" in lines[i]):
            return None
        attr = {"inline": "#[inline]", "noinline": "#[inline(never)]", "caller": "#[track_caller]"}[kind]
        out[i] = indent + attr + " " + lines[i][len(indent):]
        return out
    if kind == "newfn":
        out[i] += (f" #[inline(never)] fn __editsweep_new(x: u32) -> u32 {{ x.rotate_left(5) ^ {tag} }}"
                   f" ::std::hint::black_box(__editsweep_new(::std::hint::black_box({tag}u32)));")
        return out
    end = body_end(lines, i)
    if end is None:
        return None
    if kind == "delstmt":
        depth = 0
        for j in range(i + 1, end):
            t = lines[j].strip()
            if (t.endswith(";") and not t.startswith(("let ", "return", "//", "break", "continue"))
                    and "{" not in t and "}" not in t and lines[j - 1].rstrip().endswith((";", "{", "}"))
                    and not t.startswith((")", "."))):
                out[j] = lines[j].replace(t, "// " + t, 1)
                return out
        return None
    if kind == "literal":
        for j in range(i + 1, end):
            t = lines[j]
            if t.strip().startswith(("//", "#")) or "cfg" in t or "'\"'" in t or 'r"' in t or "r#" in t:
                continue
            m = re.search(r'(?<![\w\\])"(?=[A-Za-z])', t)
            if m:
                out[j] = t[:m.end()] + "x" + t[m.end():]
                return out
        return None
    raise ValueError(f"unknown edit kind {kind}")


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
    same_line, revert, kinds = False, False, ["body"]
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
            b = next(it)
            # `stock`: stock rustc itself, e.g. its own incremental edit loop
            # (`--backend stock --no-ref -- -Cincremental=DIR`).
            backend = b if b == "stock" else os.path.abspath(b)
        elif a == "--no-ref":
            ref = False
        elif a == "--check":
            check = True
        elif a == "--stock":
            stock = True
        elif a == "--same-line":
            same_line = True
        elif a == "--revert":
            revert = True
        elif a == "--kinds":
            kinds = next(it).split(",")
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
    refkv = {k: v for k, v in kv.items() if k not in ("PLIRON_CGUCACHE", "PLIRON_CODECACHE", "PLIRON_PIPECACHE",
                                                       "PLIRON_PIPECACHE_SLRANK", "PLIRON_PIPECACHE_LABRANK",
                                                       "PLIRON_TRACE")}
    refkv["PLIRON_CGUCACHE"] = "0"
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
    # `n` edits of each kind, each on a function no other edit takes.
    pool = candidates(root_dir, seed, 1 << 30)
    picks, used = [], set()
    for kind in kinds:
        got = 0
        for path, i, indent in pool:
            if got == n:
                break
            if (path, i) in used:
                continue
            lines = open(path, encoding="utf-8").read().split("\n")
            if apply_edit(kind, lines, i, indent, 1000, same_line) is None:
                continue
            used.add((path, i))
            picks.append((kind, path, i, indent))
            got += 1
    print(f"editsweep {crate}: {len(picks)} edits ({','.join(kinds)}) from {root_dir}, seed {seed}, "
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
    skipped = 0
    for k, (kind, path, i, indent) in enumerate(picks, 1):
        text = open(path, encoding="utf-8").read()
        lines = text.split("\n")
        name = re.search(r"fn\s+(\w+)", lines[i]).group(1)
        rel = os.path.relpath(path, c["cwd"])
        lines = apply_edit(kind, lines, i, indent, 1000 + k, same_line)
        try:
            with open(path, "w", encoding="utf-8") as f:
                f.write("\n".join(lines))
            wlog = os.path.join(out, f"e{k}.warm.log")
            w = cap.measure(crate, backend, kv, extra=extra, keep_cache=cache, keep_log=wlog)
            row = {"edit": f"{kind} {rel}:{i + 1} {name}", "warm_G": round(insn(w), 2), "rc": w["rc"],
                   "tier": stats(wlog), "hash": w["hash"]}
            if ref or w["rc"] != 0:
                rr = cap.measure(crate, backend, refkv, extra=extra)
                if w["rc"] != 0 and rr["rc"] != 0:
                    # The edit does not compile: not the tier's doing.
                    row = {"edit": row["edit"], "skipped": "does not compile"}
                    skipped += 1
                    print(json.dumps(row), flush=True)
                    continue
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
        if revert:
            rv = cap.measure(crate, backend, kv, extra=extra, keep_cache=cache,
                             keep_log=os.path.join(out, f"e{k}.revert.log"))
            row["revert_G"] = round(insn(rv), 2)
            row["revert_same"] = rv["hash"] == base_hash
        ok = (w["rc"] == 0 and row.get("same", True) and row.get("check", "ok") == "ok"
              and row.get("revert_same", True))
        bad |= not ok
        rows.append(row)
        print(json.dumps(row), flush=True)
    warm = [r["warm_G"] for r in rows if r["rc"] == 0]
    if warm:
        warm.sort()
        print(f"summary: {len(rows)} edits ({skipped} more skipped), warm median {warm[len(warm) // 2]:.2f}G "
              f"(min {warm[0]:.2f}, max {warm[-1]:.2f}), "
              f"{'all objects equal the cold reference' if not bad else 'MISMATCH'}", flush=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
