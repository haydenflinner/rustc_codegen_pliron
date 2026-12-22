#!/usr/bin/env python3
"""abl.py CRATE TAG:K=V,K=V ...  build variants (2 at a time) and print totals + class deltas vs CRATE-base"""
import sys, os, subprocess, concurrent.futures as cf
H=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,H); from lib import *
crate=sys.argv[1]; vs=sys.argv[2:]
def run(v):
    tag,_,kv=v.partition(':'); kvs=[x for x in kv.split(',') if x]
    r=subprocess.run([H+'/b.py',crate,'pliron',tag]+kvs,capture_output=True,text=True)
    return tag, r.stdout.strip()+r.stderr.strip()[-300:]
vs_b=[v for v in vs if not os.path.isdir(os.path.join(OUT,crate+'-'+v.partition(':')[0])) or os.environ.get('REBUILD')]
with cf.ThreadPoolExecutor(2) as ex:
    for tag,o in ex.map(run,vs_b): print(o)
bf,bs=load(f'{crate}-base'); hb=hist(bf,bs); tb=sum(hb.values())
keys=['data','mem','move','branch','compute','cmp','stack','frame','pad:gap','pad:nop','const','call','select','ext','trap']
print(f"{'variant':12} {'total':>8} {'delta':>7} "+' '.join(f'{k[:7]:>7}' for k in keys))
for v in ['base']+[v.partition(':')[0] for v in vs]:
    f,s=load(f'{crate}-{v}'); h=hist(f,s); t=sum(h.values())
    print(f"{v:12} {t:8} {t-tb:+7} "+' '.join(f'{h[k]-hb[k]:+7}' for k in keys))
