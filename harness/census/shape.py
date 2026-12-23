#!/usr/bin/env python3
"""Shape of CLIF-pipeline + compile cost from clif-check CLIF_CHECK_FNDUMP files.

For each step and for the totals: total time, share, the exponent b of
time ~ insts^b (least squares on log-log over functions where the step ran),
share of the step's time spent in the top 1% of functions by size, and
ns per instruction in size buckets.
"""
import sys, math, collections

rows = []
for path in sys.argv[1:]:
    for line in open(path):
        f = line.rstrip('\n').split('\t')
        if len(f) < 3:
            continue
        name, insts, blocks = f[0], int(f[1]), int(f[2])
        steps = {}
        for kv in f[3:]:
            k, _, v = kv.partition('=')
            steps[k] = int(v)
        rows.append((name, insts, blocks, steps))

def fit(pts):
    pts = [(math.log(x), math.log(y)) for x, y in pts if x > 0 and y > 0]
    n = len(pts)
    if n < 20:
        return float('nan')
    mx = sum(p[0] for p in pts) / n; my = sum(p[1] for p in pts) / n
    sxx = sum((p[0] - mx) ** 2 for p in pts); sxy = sum((p[0] - mx) * (p[1] - my) for p in pts)
    return sxy / sxx if sxx else float('nan')

N = len(rows)
tot_insts = sum(r[1] for r in rows)
pipe = [(r[1], sum(v for k, v in r[3].items() if k != 'compile')) for r in rows]
comp = [(r[1], r[3].get('compile', 0)) for r in rows]
P = sum(y for _, y in pipe); C = sum(y for _, y in comp)
print(f'{N} functions, {tot_insts} CLIF insts; pipeline {P/1e9:.2f}s, compile {C/1e9:.2f}s')
sz = sorted(rows, key=lambda r: -r[1])
top1 = set(r[0] for r in sz[:max(1, N // 100)])
top10 = set(r[0] for r in sz[:max(1, N // 10)])
ins_top1 = sum(r[1] for r in sz[:max(1, N // 100)])
ins_top10 = sum(r[1] for r in sz[:max(1, N // 10)])
print(f'top 1% fns by size hold {100*ins_top1/tot_insts:.1f}% of insts, top 10% {100*ins_top10/tot_insts:.1f}%')

def bucket(n):
    for b in (16, 64, 256, 1024, 4096, 16384):
        if n <= b:
            return b
    return 10**9
def report(label, pts, names):
    T = sum(y for _, y in pts) or 1
    t1 = sum(y for (x, y), n in zip(pts, names) if n in top1)
    t10 = sum(y for (x, y), n in zip(pts, names) if n in top10)
    b = fit(pts)
    bk = collections.defaultdict(lambda: [0, 0])
    for x, y in pts:
        bk[bucket(x)][0] += y; bk[bucket(x)][1] += x
    npi = ' '.join(f'{k if k < 10**9 else "big"}:{v[0]/max(v[1],1):.0f}' for k, v in sorted(bk.items()))
    print(f'{label:16s} {T/1e9:7.2f}s  b={b:4.2f}  top1%={100*t1/T:5.1f}  top10%={100*t10/T:5.1f}  ns/inst by size {npi}')

names = [r[0] for r in rows]
print('\nexponent b: time ~ insts^b; top1%/top10%: share of the time in the largest functions')
report('PIPELINE', pipe, names)
report('COMPILE', comp, names)
allsteps = collections.Counter()
for r in rows:
    for k, v in r[3].items():
        allsteps[k] += v
print('\nsteps by total time (top 40)')
for k, v in allsteps.most_common(40):
    pts = [(r[1], r[3][k]) for r in rows if k in r[3]]
    nm = [r[0] for r in rows if k in r[3]]
    report(k, pts, nm)
# step time share in size classes: is the pipeline's mix the same in small and big functions?
print('\nwhere each size class spends: share of top steps')
for lo, hi in ((0, 64), (64, 512), (512, 4096), (4096, 10**9)):
    sel = [r for r in rows if lo < r[1] <= hi]
    tt = collections.Counter()
    for r in sel:
        for k, v in r[3].items():
            tt[k] += v
    T = sum(tt.values()) or 1
    ins = sum(r[1] for r in sel)
    print(f'({lo},{hi}] {len(sel)} fns {ins} insts {T/1e9:.2f}s {T/max(ins,1):.0f}ns/inst: ' + ', '.join(f'{k} {100*v/T:.0f}%' for k, v in tt.most_common(8)))
