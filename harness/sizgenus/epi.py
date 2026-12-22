import sys, os, re, collections
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from lib import *
def epi(f):
    rets=0; epib=0; tails=0; saves=0
    for s,ins in f.items():
        n=len(ins)
        for i,(op,a,ad) in enumerate(ins):
            if op=='ret' or (op=='b' and i>0 and cls(*ins[i-1][:2],i-1,n)=='frame' and ins[i-1][0]=='ldp'):
                if op=='ret': rets+=1
                else: tails+=1
                k=i-1
                while k>=0 and cls(ins[k][0],ins[k][1],k,n)=='frame' and ins[k][0] in ('ldp','ldr','ldur','add','mov'): epib+=4; k-=1
            if i<8 and op=='stp' and cls(op,a,i,n)=='frame': saves+=1
    return rets,tails,epib,saves
for cr in sys.argv[1:]:
    for side in ('llvm','base'):
        f,_=load(f'{cr}-{side}'); r,t,e,sv=epi(f)
        print(f"{cr:15} {side:5} funcs {len(f):5} ret {r:5} frame-tailcall {t:4} epilogue-bytes {e:7} prologue stp {sv}")
