#!/usr/bin/env -S python3 -I
# r[verify model.parity]
# r[verify wasm.size]
# r[verify verify.card.rating]
# r[verify verify.card.attribute]
"""Measure LLVM parity on every axis and write one summary.

Usage: harness/parity.py [--skip native,wasm,ctime,stack] [--from-logs]

Runs, one after another so they don't perturb each other (~20 min):
  native  bench/run.sh        benchfmt epochs, pliron vs LLVM (benchstat)
  wasm    bench/wasm/run.sh   same kernels on wasm32 in node
  ctime   harness/ctime.py    compile time, peak RSS, machine-code bytes
  stack   harness/frames.py   frame bytes on functions both backends define

The summary opens with the parity card: one rating per category and an
overall (see CARD below). Correctness comes from the latest saved runs of
the slow suites, which this script doesn't rerun: selfhost/verify.sh (UI,
stage 2 vs stage 1), harness/crates.py and the fuzz suite.

Logs go to target/parity/<leg>.log; the parsed table (ratio = pliron/LLVM,
< 1 means pliron is faster) and geomeans go to target/parity/summary.md
and summary.json. --from-logs re-parses existing logs without rerunning.
Paste summary.md's tables into docs/PARITY.md when they move.

Noise: kernels within ±3% are parity on a quiet machine; run nothing
else heavy meanwhile (the gate, other agents' builds) or the numbers lie.
"""
import argparse, json, math, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target/parity")


def _git_bash():
    """On Windows, subprocess finds the WSL stub (System32\\bash.exe) before
    Git Bash. Prefer the Git install; fall back to PATH minus the stubs."""
    cands = [r"C:\Program Files\Git\bin\bash.exe",
             r"C:\Program Files (x86)\Git\bin\bash.exe",
             shutil.which("bash")]
    for c in cands:
        if c and os.path.isfile(c) and "system32" not in c.lower() \
                and "windowsapps" not in c.lower():
            return c
    return "bash"


SH = [_git_bash()] if os.name == "nt" else []
PY = [sys.executable, "-I"] if os.name == "nt" else []
LEGS = {
    "native": SH + ["bench/run.sh"],
    "wasm": SH + ["bench/wasm/run.sh"],
    "ctime": PY + ["harness/ctime.py"],
    "stack": PY + ["harness/frames.py"],
}

# The parity card. Each category reduces to one ratio r = pliron / LLVM
# (lower is better) and rates 100 + 50 * log2(1/r), clamped to [0, 150]:
# parity is 100, twice as good 150, half as good 50. The log scale makes
# the weighted overall a weighted geomean of the ratios, so 2x better on
# one axis exactly offsets 2x worse on another of equal weight. Weights
# are a judgement call; change them here.
# r[impl verify.card.rating]
# r[impl verify.card.attribute]
CARD = [
    # code, name, weight
    ("SPD", "runtime speed", 30),
    ("CMP", "compile time", 15),
    ("MEM", "compile memory", 10),
    ("SIZ", "code size", 10),
    ("STK", "stack frames", 15),
    ("COR", "correctness", 20),
]
VERIFY = os.environ.get("PLIRON_VERIFY_OUT") or os.path.join(ROOT, "../rust-sh/verify-out")


def parse_native(text):
    """bench/run.sh tees two benchfmt outputs — LLVM epochs first, then
    pliron epochs (each block starts with a `goos:` header). Per-kernel
    ratio = median(pliron ns/op) / median(llvm ns/op)."""
    import statistics
    blocks = re.split(r"(?m)^goos:", text)[1:]
    med = []
    for block in blocks[:2]:
        per = {}
        for line in block.splitlines():
            f = line.split()
            if len(f) >= 4 and f[0].startswith("Benchmark"):
                name = f[0][len("Benchmark"):].rsplit("-", 1)[0].lower()
                try:
                    per.setdefault(name, []).append(float(f[2]))
                except ValueError:
                    pass
        med.append({k: statistics.median(v) for k, v in per.items()})
    if len(med) < 2:
        return {}
    rows = {}
    for name, plir_ns in med[1].items():
        llvm_ns = med[0].get(name)
        if llvm_ns:
            rows[name] = {"pliron_ms": plir_ns * 1e-6, "llvm_ms": llvm_ns * 1e-6,
                          "ratio": plir_ns / llvm_ns}
    return rows


def parse_wasm(text):
    rows = {}
    for line in text.splitlines():
        m = re.match(r"^(\w+)\s+([\d.]+)ms\s+([\d.]+)ms\s+(-?[\d.]+)%(.*)$", line)
        if m:
            rows[m.group(1)] = {"llvm_ms": float(m.group(2)), "pliron_ms": float(m.group(3)),
                                "ratio": 1 + float(m.group(4)) / 100,
                                "note": m.group(5).strip()}
    sizes = re.findall(r"^(\w+)\s+\S+\.wasm \((\d+) B\)", text, re.M)
    return rows, {k: int(v) for k, v in sizes}


def geomean(rs):
    rs = [r for r in rs if r and r > 0]
    return math.exp(sum(map(math.log, rs)) / len(rs)) if rs else None


def rating(r):
    return None if not r else max(0.0, min(150.0, 100 + 50 * math.log2(1 / r)))


def lines(path):
    return [l.strip() for l in open(path) if l.strip()] if os.path.exists(path) else None


def age_info(path):
    """(human_label, age_days_or_None)."""
    if not os.path.exists(path):
        return "missing", None
    h = (time.time() - os.path.getmtime(path)) / 3600
    d = h / 24
    return (f"{h:.0f} h old" if h < 48 else f"{d:.0f} d old"), d


def age(path):
    return age_info(path)[0]


# Staleness thresholds (days) for saved correctness suites. A run past its
# threshold stays counted in COR so the number never silently jumps, but is
# visibly marked AGING / STALE in the card and recorded in summary.json.
COR_FRESH_DAYS = {"crates": (7, 14), "fuzz": (7, 14), "ui": (14, 30)}


def _age_tag(suite, path):
    lbl, days = age_info(path)
    if days is None:
        return lbl, "missing"
    aging, stale = COR_FRESH_DAYS.get(suite, (7, 14))
    if days > stale:
        return f"{lbl}, STALE", "stale"
    if days > aging:
        return f"{lbl}, aging", "aging"
    return lbl, "fresh"


def correctness():
    """{suite: (ratio, detail, freshness)} from the latest saved runs. Each
    suite's ratio is (pliron failures + 1) / (LLVM failures + 1): the +1 keeps
    a clean run finite, and one failure against none rates 50. Never below
    parity for the UI suite, and small reruns don't count."""
    out = {}
    s2p = os.path.join(VERIFY, "stage2.failures")
    s1, s2 = lines(os.path.join(VERIFY, "stage1.failures")), lines(s2p)
    if s1 is not None and s2 is not None and not os.path.exists(os.path.join(VERIFY, "stage2.incomplete")):
        only2, only1 = set(s2) - set(s1), set(s1) - set(s2)
        tag, state = _age_tag("ui", s2p)
        # Capped at parity: stage-1-only failures on this box are
        # environment issues (dsymutil, backtraces), not LLVM codegen.
        out["ui"] = (max(1.0, (len(only2) + 1) / (len(only1) + 1)),
                     f"{len(only2)} stage-2-only vs {len(only1)} stage-1-only ({tag})", state)
    cp = os.path.join(ROOT, "target/crates/report.json")
    # A `--only` rerun or a one-seed bisect overwrites the same result
    # files; only a run of real size counts.
    if os.path.exists(cp) and len(rows := json.load(open(cp))) >= 10:
        bad = sum(max(len(r.get("pliron_only", [])), r["status"] in ("ICE", "BUILD", "FAIL", "TIMEOUT"))
                  for r in rows)
        tag, state = _age_tag("crates", cp)
        tiers = []
        for t in (2, 3):
            tp = os.path.join(ROOT, f"target/crates/report-tier{t}.json")
            if os.path.exists(tp):
                ttag, _ = _age_tag("crates", tp)
                tiers.append(f"t{t}: {ttag}")
            else:
                tiers.append(f"t{t}: missing")
        extra = f"; {', '.join(tiers)}" if tiers else ""
        out["crates"] = (bad + 1, f"{bad} pliron-only across {len(rows)} crates ({tag}{extra})", state)
    fp = os.path.join(ROOT, "target/harness/fuzz/results.json")
    if os.path.exists(fp) and len(res := json.load(open(fp))) >= 100:
        bad = sum(v[0] != "pass" for v in res.values())
        tag, state = _age_tag("fuzz", fp)
        out["fuzz"] = (bad + 1, f"{bad} of {len(res)} seeds ({tag})", state)
    return out


def card(native, wasm, sizes, ctime, stack):
    """[(code, name, weight, ratio, detail)] for the categories with data."""
    rows = (ctime or {}).get("rows", [])
    schema = (ctime or {}).get("schema", "ctime-v1")
    subsets = (ctime or {}).get("subset_geomeans") or {}
    sub_txt = lambda key: ", ".join(
        f"{lbl} {subsets[lbl][key]:.3f}" for lbl in ("v2", "v1")
        if lbl in subsets and f"ctime-{lbl}" != schema and subsets[lbl].get(key)
    )
    def _with_sub(base, key):
        st = sub_txt(key)
        return f"{base}; {st}" if st else base
    col = lambda k: [r[k] for r in rows if r.get(k)]
    gn, gw = geomean([r["ratio"] for r in native.values()]), geomean([r["ratio"] for r in wasm.values()])
    spd = geomean([g for g in (gn, gw) if g])
    wsz = sizes["pliron"] / sizes["llvm"] if sizes.get("llvm") and sizes.get("pliron") else None
    cor = correctness()
    have = {
        "SPD": (spd, " · ".join(f"{k} {g:.3f}" for k, g in (("native", gn), ("wasm", gw)) if g)),
        "CMP": (geomean(col("ratio")), _with_sub(f"{len(col('ratio'))} inputs ({schema})", "cmp")),
        "MEM": (geomean(col("rss_ratio")), _with_sub(f"peak RSS, {len(col('rss_ratio'))} inputs ({schema})", "mem")),
        "SIZ": (geomean(col("size_ratio") + ([wsz] if wsz else [])),
                _with_sub(f"machine code, {len(col('size_ratio'))} inputs ({schema})"
                          + (f" + wasm module {wsz:.2f}" if wsz else ""), "siz")),
        "STK": ((stack or {}).get("ratio"),
                f"{stack['input']}, {stack['shared_fns']} shared fns" if stack else ""),
        "COR": (geomean([r for r, _, _ in cor.values()]),
                " · ".join(f"{k}: {d}" for k, (_, d, _) in cor.items())),
    }
    return [(c, n, w) + have[c] for c, n, w in CARD if have[c][0]]


def card_md(rows):
    tot = sum(w for _, _, w, _, _ in rows)
    ovr = sum(w * rating(r) for _, _, w, r, _ in rows) / tot if tot else None
    miss = [c for c, _, _ in CARD if c not in {r[0] for r in rows}]
    worst = min(rows, key=lambda row: rating(row[3])) if rows else None
    wtxt = f", worst: {worst[0]} **{rating(worst[3]):.0f}** ({worst[3]:.3f}x)" if worst else ""
    md = [f"## Parity card: **{ovr:.0f}** overall" + wtxt + (f" (no data: {', '.join(miss)})" if miss else ""), "",
          "| " + " | ".join(c for c, *_ in rows) + " |", "|" + "---|" * len(rows),
          "| " + " | ".join(f"**{rating(r):.0f}**" for _, _, _, r, _ in rows) + " |", "",
          "| category | weight | pliron/LLVM | rating | from |", "|---|---|---|---|---|"]
    md += [f"| {c} {n} | {w} | {r:.3f} | {rating(r):.0f} | {d} |" for c, n, w, r, d in rows]
    md += ["", "Rating = 100 + 50·log2(LLVM/pliron), clamped to 0–150: 100 is parity, "
           "150 twice as good, 50 half as good. Overall = weighted mean of ratings."]
    stale = [k for k, (_, _, st) in correctness().items() if st == "stale"]
    if stale:
        md.append("")
        md.append(f"NOTE: stale correctness suites ({', '.join(sorted(stale))}) — refresh before trusting COR.")
    return md, ovr


def table(rows):
    out = ["| kernel | LLVM | pliron | pliron/LLVM |", "|---|---|---|---|"]
    for k in sorted(rows):
        r = rows[k]
        flag = " ◄ faster" if r["ratio"] < 0.97 else (" ▲ slower" if r["ratio"] > 1.03 else "")
        out.append(f"| {k} | {r['llvm_ms']:.3f} ms | {r['pliron_ms']:.3f} ms | {r['ratio']:.3f}{flag} |")
    return out


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("--skip", default="")
    ap.add_argument("--from-logs", action="store_true")
    a = ap.parse_args()
    os.makedirs(OUT, exist_ok=True)
    skip = set(filter(None, a.skip.split(",")))
    for leg, cmd in LEGS.items():
        if leg in skip or a.from_logs:
            continue
        print(f"parity: running {leg} ...", flush=True)
        with open(os.path.join(OUT, f"{leg}.log"), "w") as f:
            subprocess.run(cmd, cwd=ROOT, stdout=f, stderr=subprocess.STDOUT)
    rd = lambda leg: open(os.path.join(OUT, f"{leg}.log"), encoding="utf-8",
                          errors="replace").read() \
        if os.path.exists(os.path.join(OUT, f"{leg}.log")) else ""
    native = parse_native(rd("native"))
    wasm, sizes = parse_wasm(rd("wasm"))
    ctp = os.path.join(OUT, "ctime.json")
    ctime = json.load(open(ctp)) if os.path.exists(ctp) else None
    skp = os.path.join(OUT, "stack.json")
    stack = json.load(open(skp)) if os.path.exists(skp) else None
    crows = card(native, wasm, sizes, ctime, stack)
    rev = subprocess.run(SH + ["harness/src-rev.sh"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    host = subprocess.run(["rustc", "-vV"], cwd=ROOT, capture_output=True, text=True).stdout
    host = re.search(r"host: (\S+)", host).group(1) if "host:" in host else "?"
    md = [f"# Parity run — {time.strftime('%Y-%m-%d')}, {host}, backend {rev}", ""]
    gn, gw = geomean([r["ratio"] for r in native.values()]), geomean([r["ratio"] for r in wasm.values()])
    cmd, ovr = card_md(crows)
    md += cmd + ["", "## Axes", ""]
    md += ["| axis | pliron/LLVM |", "|---|---|"]
    if gn:
        md.append(f"| native runtime (geomean, {len(native)} kernels) | {gn:.3f} |")
    if gw:
        md.append(f"| wasm runtime (geomean, {len(wasm)} kernels) | {gw:.3f} |")
    if sizes.get("llvm") and sizes.get("pliron"):
        md.append(f"| wasm module size | {sizes['pliron'] / sizes['llvm']:.2f} ({sizes['pliron'] // 1024} KiB vs {sizes['llvm'] // 1024} KiB) |")
    for r in (ctime or {}).get("rows", []):
        if r.get("ratio"):
            md.append(f"| compile time: {r['input']} | {r['ratio']:.2f} ({r['pliron_s']:.2f} s vs {r['llvm_s']:.2f} s) |")
    if native:
        md += ["", "## Native runtime", ""] + table(native)
    if wasm:
        md += ["", "## Wasm runtime", ""] + table(wasm)
    open(os.path.join(OUT, "summary.md"), "w", encoding="utf-8").write("\n".join(md) + "\n")
    cor_state = {k: st for k, (_, _, st) in correctness().items()}
    stale = sorted(k for k, st in cor_state.items() if st == "stale")
    with open(os.path.join(OUT, "summary.json"), "w", encoding="utf-8") as jf:
        json.dump({"rev": rev, "host": host, "native": native, "wasm": wasm, "wasm_sizes": sizes,
                   "ctime": ctime, "native_geomean": gn, "wasm_geomean": gw, "stack": stack,
                   "correctness_freshness": cor_state, "stale_suites": stale,
                   "card": {"overall": ovr, "worst": (min(crows, key=lambda row: rating(row[3]))[0] if crows else None), "categories": {c: {"weight": w, "ratio": r, "rating": rating(r),
                                                                "detail": d} for c, _, w, r, d in crows}}},
                  jf, indent=1)
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    print("\n".join(md))


if __name__ == "__main__":
    main()
