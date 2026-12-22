import sys, os, collections
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from lib import *
for d in sys.argv[1:]:
    f,s=load(d)
    base=collections.defaultdict(list)
    for n in f: base[n.rstrip("'")].append(n)
    extra=sum(sum(s[x] for x in v[1:]) for v in base.values() if len(v)>1)
    nd=sum(len(v)-1 for v in base.values() if len(v)>1)
    tot=sum(s.values())
    print(f"{d}: {tot} B, {len(base)} distinct, {nd} extra copies of same symbol = {extra} B ({100*extra/tot:.1f}%)")
