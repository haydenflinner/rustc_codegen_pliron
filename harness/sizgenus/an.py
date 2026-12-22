import sys, os, collections
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from lib import *
L,Ls=load(sys.argv[1]); P,Ps=load(sys.argv[2])
hl,hp=hist(L,Ls),hist(P,Ps)
print(f"{'class':10} {'llvm':>8} {'pliron':>8} {'delta':>8}")
for k in sorted(set(hl)|set(hp), key=lambda k:-(hp[k]-hl[k])):
    print(f"{k:10} {hl[k]:8} {hp[k]:8} {hp[k]-hl[k]:+8}")
print(f"{'total':10} {sum(hl.values()):8} {sum(hp.values()):8} {sum(hp.values())-sum(hl.values()):+8}")
both=set(L)&set(P); ol=set(L)-set(P); op=set(P)-set(L)
print(f"matched {len(both)}: llvm {sum(Ls[s] for s in both)} pliron {sum(Ps[s] for s in both)}; only-llvm {len(ol)} {sum(Ls[s] for s in ol)} B; only-pliron {len(op)} {sum(Ps[s] for s in op)} B")
N=int(sys.argv[3]) if len(sys.argv)>3 else 20
rows=sorted(((Ps.get(s,0)-Ls.get(s,0)),s) for s in set(L)|set(P))
for d,s in rows[::-1][:N]: print(f"{d:+7} {Ls.get(s,0):6} {Ps.get(s,0):6} {s[:150]}")
print('...'); 
for d,s in rows[:8]: print(f"{d:+7} {Ls.get(s,0):6} {Ps.get(s,0):6} {s[:150]}")
