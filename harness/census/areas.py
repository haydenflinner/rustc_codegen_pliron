#!/usr/bin/env python3
"""Group census.py's (phase, pass) rows into areas comparable with LLVM's.

usage: TOPN=1000 census.py < X.txt > c.txt; areas.py c.txt
"""
import sys, re, collections
AREA = [
 ('inliner', r'^ir-opt (inline|partinline|inline_cost|fastpath|xcgu.*|iropt_head:rcp::xcrate.*)$'),
 ('sroa/slots', r'^(ir-opt (sroa|constload)|clif-pipe (slotmerge|slotprom|slotconst|deadslot|vecslotfwd|slotprov)\d*)$'),
 ('memory fwd/dse/aa', r'^(ir-opt (memcpyopt|nocapture|nowrite|callgvn|guardelim|state|retarg|nnret|nounwind|willreturn|spec|xoridem)|clif-pipe (loadfwd|dse|lcse|dgvn|scopedfwd|memspec|memcmpk|ldmerge|ldnarrow|webmerge|splink)\w*)$'),
 ('cfg restructuring', r'^clif-pipe (jumpthread|jtround|jtvec|ifconv|sameargs|mergechain|edgespec|tailmergep?|taildup\w*|edgefwd|edgesink|mergethread|brthread|joincmp|constbr|unreach|celim|stubhoist|paramsink|selargs|guardsink|bittab|eqtree|switch\w*|rangefold|small_switch|cparm|exnconst|panicstub|coldmark|latchspec|nfold)\d*\w*$'),
 ('peephole/egraph/instcombine', r'^(ir-opt (instcombine|phisimp|cleanup)|clif-pipe (egraph|clifpeep|demanded|divconst|wide128\w*|selknown|selchain|i128id|cmpcancel|retest|ivrefold|nfold)\d*\w*)$'),
 ('ranges/vrp', r'^clif-pipe (vrp\w*|ranges|edgeknown|unreach\w*)$'),
 ('loops/vec', r'^clif-pipe (licm\d*|unroll\d*|bunroll|punroll|loopvec|slp\d*|slprec|indvars\d*|ivmerge|ivptr|ivdown|ivsr|lsr|looprot\d*|loopdel|loopidiom\d*|loopversion|mintrip|bcheck|unswitch|lf|wmerge|induct\d*|fuse|cparm)$'),
 ('pipeline infra (stepcache/knobs/gates)', r'^clif-pipe \?$'),
 ('cranelift ir copies', r'^clif-pipe cl:ir$'),
 ('regalloc', r'^cl-compile regalloc2$'),
 ('isel/emit/vcode', r'^cl-compile '),
 ('mir->pliron (front)', r'^codegen-front '),
 ('pliron->clif (lower)', r'^lower '),
 ('object/dwarf', r'^object '),
]
tot = collections.Counter(); rest = collections.Counter()
insec = False
for line in open(sys.argv[1]):
    if line.startswith('## '):
        insec = line.startswith('## passes'); continue
    if not insec: continue
    m = re.match(r'^(\S+)\s+(.*?)\s+([\d.]+)G\s+[\d.]+%', line)
    if not m or line.startswith('## '): continue
    ph, pa, v = m.group(1), m.group(2).strip(), float(m.group(3))
    if ph in ('frontend',) or ph.startswith('llvm'): continue
    key = f'{ph} {pa}'
    for a, rx in AREA:
        if re.match(rx, key):
            tot[a] += v; break
    else:
        a = 'other ' + ph; tot[a] += v; rest[key] += v
T = sum(tot.values())
for a, v in tot.most_common(): print(f'{a:40s} {v:8.1f}G {100*v/T:5.1f}%')
print('unmapped top:', ', '.join(f'{k}={v:.1f}' for k, v in rest.most_common(12)))
