import sys, os, re, collections
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from lib import *
def census(f):
    c=collections.Counter()
    for s,ins in f.items():
        n=len(ins)
        for i,(op,a,ad) in enumerate(ins):
            nx=ins[i+1] if i+1<n else ('','',0)
            if op=='cmp' and re.search(r', #0x0$',a) and nx[0] in ('b.eq','b.ne'): c['cmp #0; b.eq/ne (cbz-able)']+=1
            if op=='tst' and nx[0] in ('b.eq','b.ne') and re.search(r'#0x([0-9a-f]+)$',a):
                v=int(re.search(r'#0x([0-9a-f]+)$',a).group(1),16)
                if v&(v-1)==0: c['tst #pow2; b.cc (tbz-able)']+=1
            if op=='b' and i+1<n and re.search(r'0x([0-9a-f]+)',a) and int(re.search(r'0x([0-9a-f]+)',a).group(1),16)==nx[2]: c['b to next (fallthrough)']+=1
            if op.startswith('b.') and i+1<n and nx[0]=='b': c['b.cc; b (two-way branch)']+=1
            if op=='mov' and re.match(r'([xw]\d+), \1$',a): c['mov r, r (identity)']+=1
            if op in ('and','uxtb','uxth') and i>0: pass
            if op in ('uxtb','uxth','sxtb','sxth','sxtw','uxtw'): c['extend insn']+=1
            if op=='mov' and i+1<n and nx[0]=='mov':
                d1,s1=[x.strip() for x in a.split(',')[:2]]; 
                p=[x.strip() for x in nx[1].split(',')[:2]]
                if len(p)==2 and p[0]==s1 and p[1]==d1: c['mov a,b; mov b,a (swap-ish)']+=1
            if op=='ldr' and '[sp' in a and i>0 and ins[i-1][0]=='str' and ins[i-1][1].split(',',1)[1]==a.split(',',1)[1]: c['str slot; ldr slot (reload right after spill)']+=1
    return c
for cr in sys.argv[1:]:
    L,_=load(cr+'-llvm'); P,_=load(cr+'-base')
    cl,cp=census(L),census(P)
    print(f"== {cr} (count llvm / pliron / delta bytes)")
    for k in sorted(set(cl)|set(cp), key=lambda k:-(cp[k]-cl[k])): print(f"  {k:44} {cl[k]:6} {cp[k]:6} {4*(cp[k]-cl[k]):+7}")
