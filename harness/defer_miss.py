#!/usr/bin/env python3
"""Measure the `PLIRON_UNROLL_KEEP_VEC` deferral-miss rate on a CLIF corpus.

Runs `clif-check report` twice with `PLIRON_LOOPVEC_BAND1=1` (once with
`PLIRON_UNROLL_KEEP_VEC=0`, once with `=1`), diffs per-function `insts_after`
and `loopvec` conversion counts, and probes every function that either changed
output or triggered `unroll: skip ...` to report exact and pre-egraph deferral
hit/miss counts plus the top `loopvec` bail reasons.

Usage:
  harness/defer_miss.py <corpus-dir> [--bin target/fast/clif-check] [--json OUT]
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import re
import subprocess
import sys
import tempfile


EXACT_RE = re.compile(r"unroll: skip block\d+ — loopvec wants loop")
DEFER_RE = re.compile(r"unroll: skip block\d+ — defer for loopvec")
VEC_RE = re.compile(r"\bvec (?:rem )?block\d+:")
BAIL_RE = re.compile(r"vec bail [^:]+: (.+)")


def run_report(bin_path: str, corpus: str, keep_vec: bool, out_json: str, out_log: str) -> tuple[dict, str]:
    env = dict(
        os.environ,
        PLIRON_LOOPVEC_BAND1="1",
        PLIRON_UNROLL_KEEP_VEC="1" if keep_vec else "0",
        PLIRON_TRACE="pliron::unroll=debug,pliron::loopvec=debug",
    )
    with open(out_log, "w") as lf:
        subprocess.run(
            [bin_path, "report", corpus, out_json, "--jobs", "1"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=lf,
            check=True,
        )
    return json.load(open(out_json)), open(out_log, errors="replace").read()


def probe_fn(bin_path: str, path: str) -> tuple[int, int, int, int, list[str]]:
    base_env = dict(os.environ, PLIRON_LOOPVEC_BAND1="1")
    e1 = dict(base_env, PLIRON_UNROLL_KEEP_VEC="1", PLIRON_TRACE="pliron::unroll=debug,pliron::loopvec=debug")
    e0 = dict(base_env, PLIRON_UNROLL_KEEP_VEC="0", PLIRON_TRACE="pliron::loopvec=debug")
    r1 = subprocess.run([bin_path, "pipeline", path], env=e1, capture_output=True, text=True)
    r0 = subprocess.run([bin_path, "pipeline", path], env=e0, capture_output=True, text=True)
    t1 = r1.stdout + r1.stderr
    t0 = r0.stdout + r0.stderr
    ne = len(EXACT_RE.findall(t1))
    nd = len(DEFER_RE.findall(t1))
    nv1 = len(VEC_RE.findall(t1))
    nv0 = len(VEC_RE.findall(t0))
    bails = sorted(set(re.sub(r" block\d+| loop\d+", "", b) for b in BAIL_RE.findall(t1)))
    return ne, nd, nv0, nv1, bails


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("corpus", help="Corpus directory (e.g. target/corpus/smoke)")
    ap.add_argument("--bin", default="target/fast/clif-check", help="Path to clif-check binary")
    ap.add_argument("--json", help="Optional JSON output path")
    ap.add_argument("--max-changed", type=int, default=200, help="Cap per-fn pipeline probes")
    args = ap.parse_args()

    with tempfile.TemporaryDirectory() as td:
        d0, l0 = run_report(args.bin, args.corpus, False, os.path.join(td, "b0.json"), os.path.join(td, "b0.log"))
        d1, l1 = run_report(args.bin, args.corpus, True, os.path.join(td, "b1.json"), os.path.join(td, "b1.log"))

    exact_tot = len(EXACT_RE.findall(l1))
    defer_tot = len(DEFER_RE.findall(l1))
    vec0_tot = len(VEC_RE.findall(l0))
    vec1_tot = len(VEC_RE.findall(l1))

    m0 = {r["file"]: r for r in d0["functions"]}
    m1 = {r["file"]: r for r in d1["functions"]}
    changed = sorted(f for f in set(m0) & set(m1) if m0[f]["insts_after"] != m1[f]["insts_after"])

    print(f"corpus={args.corpus} ({len(m0)} fns)")
    print(f"  skips: exact={exact_tot} defer={defer_tot} total={exact_tot + defer_tot}")
    print(f"  loopvec conversions: KV=0:{vec0_tot} -> KV=1:{vec1_tot} (delta={vec1_tot - vec0_tot:+d})")
    print(f"  changed insts_after: {len(changed)} fns")

    exact_hit = exact_miss = defer_hit = defer_miss = 0
    bail_counts: collections.Counter[str] = collections.Counter()
    details = []
    for f in changed[: args.max_changed]:
        path = f if os.path.exists(f) else os.path.join(args.corpus, f)
        if not os.path.exists(path):
            continue
        ne, nd, nv0, nv1, bails = probe_fn(args.bin, path)
        gained = nv1 - nv0
        if ne + nd > 0:
            if gained > 0:
                ge = min(gained, ne)
                gd = min(gained - ge, nd)
                exact_hit += ge
                exact_miss += ne - ge
                defer_hit += gd
                defer_miss += nd - gd
            else:
                exact_miss += ne
                defer_miss += nd
                for b in bails:
                    bail_counts[b] += 1
        details.append(
            {
                "file": f,
                "before": m0[f]["insts_after"],
                "after": m1[f]["insts_after"],
                "exact": ne,
                "defer": nd,
                "vec0": nv0,
                "vec1": nv1,
                "bails": bails,
            }
        )
        print(f"    {f[:58]:58s} {m0[f]['insts_after']:4d}->{m1[f]['insts_after']:4d} exact={ne} defer={nd} vec:{nv0}->{nv1}")

    print(f"  changed-fn attribution: exact hit={exact_hit} miss={exact_miss} | defer hit={defer_hit} miss={defer_miss}")
    if bail_counts:
        print(f"  top miss bail reasons: {bail_counts.most_common(8)}")

    summary = {
        "corpus": args.corpus,
        "functions": len(m0),
        "exact_skips": exact_tot,
        "defer_skips": defer_tot,
        "vec0": vec0_tot,
        "vec1": vec1_tot,
        "changed_count": len(changed),
        "exact_hit": exact_hit,
        "exact_miss": exact_miss,
        "defer_hit": defer_hit,
        "defer_miss": defer_miss,
        "top_bails": bail_counts.most_common(12),
        "details": details,
    }
    if args.json:
        with open(args.json, "w") as out:
            json.dump(summary, out, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
