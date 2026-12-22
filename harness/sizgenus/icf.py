"""icf.py DIR..: aliases (symbols sharing an address) and identical-body bytes per object set."""
import sys,re,glob,subprocess,collections,os,hashlib
sys.path.insert(0,os.path.dirname(os.path.abspath(__file__))); from lib import *
def bodies(d):
    out={}; alias=0; aliasn=0
    for o in sorted(glob.glob(os.path.join(OUT,d,'o','*.o'))):
        byaddr=collections.defaultdict(list)
        for l in subprocess.run([B+'/llvm-nm','-n','--defined-only','--no-llvm-bc',o],capture_output=True,text=True).stdout.splitlines():
            f=l.split()
            if len(f)==3 and f[1] in 'tT' and re.fullmatch('[0-9a-f]+',f[0]) and not f[2].startswith(('ltmp','l_','_ltmp')): byaddr[int(f[0],16)].append(f[2])
        txt=subprocess.run([B+'/llvm-objdump','-dr','--no-show-raw-insn',o],capture_output=True,text=True).stdout
        cur=None; start=0; body=[]
        def flush():
            if cur: out[(o,cur)]=(start,body[:])
        for l in txt.splitlines():
            m=re.match(r'^([0-9a-f]+) <(.*)>:$',l)
            if m:
                a=int(m.group(1),16)
                if a in byaddr and m.group(2)==byaddr[a][0]:
                    flush(); cur=m.group(2); start=a; body=[]
                continue
            m=re.match(r'^\s+[0-9a-f]+:\s+(ARM64_RELOC_\S+)\s+(\S+)',l)
            if m and body: body[-1]+=' @'+m.group(2); continue
            m=re.match(r'^\s+([0-9a-f]+):\s+(\S+)\s*(.*)$',l)
            if m and cur:
                a=m.group(3).split(';')[0]
                a=re.sub(r'0x([0-9a-f]+) <[^>]*>',lambda mm:'+%x'%(int(mm.group(1),16)-start),a)
                body.append(m.group(2)+' '+a)
        flush()
        for a,names in byaddr.items():
            if len(names)>1: aliasn+=len(names)-1
    return out,aliasn
for d in sys.argv[1:]:
    bs,aliasn=bodies(d)
    g=collections.defaultdict(list); go=collections.defaultdict(list)
    for k,(st,b) in bs.items():
        h=hashlib.sha1('\n'.join(b).encode()).hexdigest()
        g[h].append(4*len(b)); go[(k[0],h)].append(4*len(b))
    sameb=sum(sum(v[1:]) for v in go.values() if len(v)>1); samen=sum(len(v)-1 for v in go.values() if len(v)>1)
    dupb=sum(sum(v[1:]) for v in g.values() if len(v)>1); dupn=sum(len(v)-1 for v in g.values() if len(v)>1)
    print(f"{d:24} symbol aliases {aliasn:4}   identical bodies beyond the first: {dupn:4} fns {dupb:7} B; same CGU {samen:4} fns {sameb:7} B")
