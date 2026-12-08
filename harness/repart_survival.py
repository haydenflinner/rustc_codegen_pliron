#!/usr/bin/env python3
"""Validate the repart copy-survival estimator against post-object bytes.

This intentionally mirrors the deliberately small decision tree in
src/repart.rs. It is validation tooling, not a second production model:
when the Rust estimator changes, update this file and compare again.
"""
import argparse, collections, os, sys
sys.path.insert(0, os.path.dirname(__file__))
import repart_size

def lowered_bytes(mir, uses, inl):
    if inl == 3 and mir >= 80: return 1200
    if mir >= 100: return 1300
    if mir >= 50: return 1000
    if uses >= 4: return 900
    if mir >= 16: return 300
    if mir <= 3: return 180
    return 110

def estimate(r):
    b = lowered_bytes(r['mir'], r.get('uses', 0), r.get('inl', 0))
    if r.get('callers', 0) == 0 or r.get('inl') == 2: return (0, 0, b)
    if r.get('inl') == 3: return (800, 200, b)
    if r.get('dcallers', 0) == 0:
        if r.get('traitimpl', 0): return (950, 0, b)
        return (20, 500, b)
    p = 110 if r.get('glue', 0) else 16
    if r['mir'] >= 80: p += 35
    if r.get('uses', 0) >= 4: p += 20
    if r.get('loopy', 0): p += 15
    return (min(p, 250), 300 if r.get('glue', 0) else 700, b)

def load_mode(crate, prefix, mode):
    td = os.path.abspath(prefix + '-' + mode)
    rows = repart_size.parse_plan(td + '-build.log')
    rlib = os.path.join(td, 'lib' + os.path.basename(crate).replace('-', '_') + '.rlib')
    if not os.path.exists(rlib):
        rlib = repart_size.rlib_for(crate, td)
    m = repart_size.measure(rlib,
        repart_size.llvm_tool('llvm-ar'), repart_size.llvm_tool('llvm-objdump'),
        repart_size.llvm_tool('llvm-nm'))
    slots = {r['slot'] for r in rows}
    byslot = {s: {} for s in slots}
    for obj in m['objects_detail']:
        hit = [s for s in slots if s in obj['file']]
        if not hit: continue
        for sym, z in obj['symbols'].items():
            byslot[hit[0]][sym] = z
            if sym.startswith('_'): byslot[hit[0]].setdefault(sym[1:], z)
    for r in rows:
        r = dict(r)
        r['bytes'] = byslot[r['slot']].get(r['sym'], 0)
        r['live'] = r['bytes'] > 0
        r['mode'] = mode
        yield r

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--crate', required=True)
    ap.add_argument('--prefix', required=True)
    ap.add_argument('--modes', default='identity,on')
    a = ap.parse_args()
    crate = os.path.abspath(os.path.expanduser(a.crate))
    rows = []
    for mode in a.modes.split(','):
        rows.extend(load_mode(crate, a.prefix, mode))
    cp = [r for r in rows if r['role'] == 'local-copy']
    print(f"rows={len(cp)} live={sum(r['live'] for r in cp)} bytes={sum(r['bytes'] for r in cp)}")
    groups = collections.defaultdict(lambda: [0, 0, 0, 0])
    for r in cp:
        p, _, b = estimate(r)
        g = groups[p]
        g[0] += 1; g[1] += r['live']; g[2] += r['bytes']; g[3] += b
    print('pred_permille rows live actual_rate mean_actual_bytes mean_pred_conditional_bytes')
    for p in sorted(groups):
        n, live, by, pred = groups[p]
        print(f'{p} {n} {live} {live/n:.3f} {by/n:.1f} {pred/n:.0f}')
    live_rows = [r for r in cp if r['live']]
    print('conditional-live actual_bytes', sum(r['bytes'] for r in live_rows),
          'predicted_bytes', sum(estimate(r)[2] for r in live_rows))
    syms = collections.defaultdict(list)
    for r in cp: syms[(r['mode'], r['sym'])].append(r)
    repeated = []
    for sym, q in syms.items():
        if len(q) < 2: continue
        ev = sum(estimate(r)[2] * estimate(r)[0] / 1000 for r in q)
        av = sum(r['bytes'] for r in q)
        repeated.append((ev, av, len(q), sym))
    print('repeated-symbol expected_duplicate_bytes', round(sum(x[0] for x in repeated)),
          'actual_duplicate_bytes', sum(x[1] for x in repeated), 'symbols', len(repeated))
    print('top repeated expected actual n symbol')
    for ev, av, n, sym in sorted(repeated, reverse=True)[:15]:
        print(round(ev), av, n, sym[1][-80:] if isinstance(sym, tuple) else sym[-80:])

if __name__ == '__main__':
    main()
