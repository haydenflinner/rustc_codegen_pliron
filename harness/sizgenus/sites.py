import sys,re,glob,subprocess,collections,os; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__))); from lib import *
c=sys.argv[1]
L,Ls=load(c+'-llvm'); P,Ps=load(c+'-comp')
refs=collections.Counter(); eh=collections.Counter(); g=set()
for o in glob.glob(os.path.join(OUT,c+'-comp','o','*.o')):
    sec=None
    for l in subprocess.run([B+'/llvm-objdump','-r',o],capture_output=True,text=True).stdout.splitlines():
        m=re.match(r'RELOCATION RECORDS FOR \[(.*)\]',l)
        if m: sec=m.group(1); continue
        f=l.split()
        if len(f)>=3 and f[1].startswith('ARM64_RELOC'):
            n=re.sub(r'\.llvm\.\d+$','',f[-1])
            if '__text' in sec: refs[n]+=1
            else: eh[n]+=1
    for l in subprocess.run([B+'/llvm-nm','--defined-only',o],capture_output=True,text=True).stdout.splitlines():
        f=l.split()
        if len(f)==3 and f[1]=='T': g.add(f[2])
only=[n for n in P if n not in L]
k=collections.Counter(); b=collections.Counter()
for n in only:
    nn=n.rstrip("'"); r=refs[nn]
    key=f"{'global' if nn in g else 'local '} sites={min(r,3) if r<3 else '3+'}"
    k[key]+=1; b[key]+=Ps[n]
for x in sorted(k): print(f"  {x:20} {k[x]:4} fns {b[x]:7} B")
print("  sites=0, split by other refs (non-text sections, minus one eh_frame FDE):")
k=collections.Counter(); b=collections.Counter(); ex=collections.defaultdict(list)
for n in only:
    nn=n.rstrip("'")
    if refs[nn]: continue
    key=('global ' if nn in g else 'local  ')+('data-referenced' if eh[nn]>1 else 'unreferenced')
    k[key]+=1; b[key]+=Ps[n]; ex[key].append((Ps[n],nn))
for x in sorted(k):
    print(f"  {x:28} {k[x]:4} fns {b[x]:7} B   e.g. {max(ex[x])[1][:110]}")
