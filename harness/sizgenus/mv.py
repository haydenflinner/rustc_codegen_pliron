import sys, os, collections
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from lib import *
def mvcls(ins):
    c=collections.Counter()
    n=len(ins)
    for i,(op,a,ad) in enumerate(ins):
        if cls(op,a,i,n)!='move': continue
        dst=a.split(',')[0].strip(); src=a.split(',')[-1].strip()
        nxt=[x[0] for x in ins[i+1:i+5]]
        prv=[x[0] for x in ins[max(0,i-3):i]]
        # find next control op
        k=i+1
        while k<n and cls(*ins[k][:2],k,n) in ('move','const','stack','mem','compute','ext','frame') and not ins[k][0].startswith(('b','ret','cb','tb')) : k+=1
        nc=ins[k][0] if k<n else 'end'
        if any(p in ('bl','blr') for p in prv[-1:]) and src in ('x0','w0','x1','w1','d0','s0'): c['after-call result']+=4
        elif nc in ('bl','blr') and re.match(r'[xwds][0-7]$',dst): c['call arg']+=4
        elif nc in ('b','ret') or nc.startswith('b.') and False: c['before jump/ret (edge/return)']+=4
        elif re.match(r'x(19|2[0-8])$',dst) and re.match(r'[xw][0-7]$',src) and i<12: c['prologue save param']+=4
        elif nc.startswith(('b.','cb','tb')): c['before cond branch']+=4
        else: c['other']+=4
    return c
L,Ls=load(sys.argv[1]); P,Ps=load(sys.argv[2])
cl=collections.Counter(); cp=collections.Counter()
for s,i in L.items(): cl+=mvcls(i)
for s,i in P.items(): cp+=mvcls(i)
for k in sorted(set(cl)|set(cp), key=lambda k:-(cp[k]-cl[k])): print(f"{k:32} {cl[k]:7} {cp[k]:7} {cp[k]-cl[k]:+7}")
