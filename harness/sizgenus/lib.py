"""Shared loader/classifier for harness/sizgenus (aarch64 Mach-O objects)."""
import subprocess, re, collections, glob, os
ROOT=os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
def _bin():
    tc=open(os.path.join(ROOT,'rust-toolchain.toml')).read().split('channel = "')[1].split('"')[0]
    env=dict(os.environ,RUSTUP_TOOLCHAIN=tc)
    sr=subprocess.check_output(['rustc','--print','sysroot'],env=env,text=True).strip()
    host=next(l.split()[-1] for l in subprocess.check_output(['rustc','-vV'],env=env,text=True).splitlines() if l.startswith('host:'))
    return os.path.join(sr,'lib','rustlib',host,'bin')
B=_bin()
OUT=os.environ.get('SIZGENUS_OUT', os.path.join(ROOT,'target','sizgenus'))
CSR=re.compile(r'\b(x(19|2[0-8]|29|30)|d(8|9|1[0-5])|lr|fp)\b')
def load(d):
    """per function (symbol from nm, aliases merged): instructions and byte size"""
    fns=collections.OrderedDict(); size={}
    for o in sorted(glob.glob(os.path.join(OUT,d,'o','*.o'))):
        secs=[]
        for l in subprocess.run([B+'/llvm-size','-A',o],capture_output=True,text=True).stdout.splitlines():
            f=l.split()
            if f and f[0]=='__text': secs.append((int(f[2]),int(f[2])+int(f[1])))
        if not secs: continue
        syms={}; aliases=[]
        for l in subprocess.run([B+'/llvm-nm','-n','--defined-only','--no-llvm-bc',o],capture_output=True,text=True).stdout.splitlines():
            f=l.split()
            if len(f)==3 and f[1] in 'tT' and re.fullmatch('[0-9a-f]+',f[0]) and not f[2].startswith(('ltmp','l_','_ltmp')):
                nm_=re.sub(r'\.llvm\.\d+$','',f[2]); ad_=int(f[0],16)
                if ad_ in syms: aliases.append(nm_)
                else: syms[ad_]=nm_
        starts=sorted(syms.items())
        names=[]
        for a,s in starts:
            while s in fns: s+="'"
            fns[s]=[]; names.append((a,s))
        import bisect
        addrs=[a for a,_ in names]
        txt=subprocess.run([B+'/llvm-objdump','-d','--no-show-raw-insn',o],capture_output=True,text=True).stdout
        for l in txt.splitlines():
            m=re.match(r'^\s+([0-9a-f]+):\s+(\S+)\s*(.*)$',l)
            if not m: continue
            ad=int(m.group(1),16); i=bisect.bisect_right(addrs,ad)-1
            if i<0: continue
            fns[names[i][1]].append((m.group(2),m.group(3).split(';')[0].strip(),ad))
        for al in aliases:
            if al not in fns: fns[al]=[]; size[al]=0
        for i,(a,s) in enumerate(names):
            se=next(e for (b,e) in secs if b<=a<e)
            end=min(names[i+1][0] if i+1<len(names) else se, se)
            size[s]=end-a
    return fns,size
def cls(op,a,i,n):
    if op=='nop': return 'pad:nop'
    if op in ('udf','brk'): return 'trap'
    if op in ('bl','blr'): return 'call'
    if op=='ret': return 'frame'
    if op in ('b','br','cbz','cbnz','tbz','tbnz') or op.startswith('b.'): return 'branch'
    if op in ('stp','ldp','str','ldr','stur','ldur','str','strb','ldrb','sturb','ldurb','strh','ldrh','ldrsw','ldrsb','ldrsh'):
        if '[sp' in a or '[x29' in a:
            if op in ('stp','ldp') and CSR.search(a.split('[')[0]): return 'frame'
            if op in ('str','ldr','stur','ldur') and CSR.search(a.split('[')[0]) and ('!' in a or '], #' in a or i<6 or i>n-6): return 'frame'
            return 'stack'
        return 'mem'
    if op in ('sub','add') and a.startswith('sp,'): return 'frame'
    if op=='mov' and a in ('x29, sp',): return 'frame'
    if op in ('mov','fmov','mov.16b','mov.8b'):
        if '#' in a or re.search(r'\b[xw]zr$',a): return 'const'
        return 'move'
    if op in ('movz','movk','movn','adrp','adr'): return 'const'
    if op=='add' and a.endswith('#0x0') and re.match(r'x\d+, x\d+, #0x0',a): return 'const'
    if op in ('cmp','cmn','tst','ccmp','ccmn','fcmp','fccmp'): return 'cmp'
    if op in ('csel','cset','csinc','csinv','csneg','cinc','csetm','cneg','fcsel'): return 'select'
    if op in ('uxtb','uxth','sxtb','sxth','sxtw','uxtw'): return 'ext'
    if op.startswith(('ld','st')): return 'mem'
    return 'compute'
def island(ins):
    """address where the function's data island (tables, literals) starts, or None"""
    if not ins: return None
    lo=None; first=ins[0][2]; last=ins[-1][2]
    for j,(op,a,ad) in enumerate(ins):
        t=None
        if op=='adr':
            nx=ins[j+1] if j+1<len(ins) else None
            reg=a.split(',')[0].strip()
            if nx and nx[0] in ('ldrb','ldrh','ldrsw','ldr') and ('['+reg+',') in nx[1]:
                m=re.search(r'0x([0-9a-f]+)',a); t=int(m.group(1),16) if m else None
        elif op in ('ldr','ldrsw') and '[' not in a:
            m=re.search(r'0x([0-9a-f]+)',a); t=int(m.group(1),16) if m else None
        if t is not None and first<t<=last and (lo is None or t<lo): lo=t
    return lo
def hist(fns,size,names=None):
    c=collections.Counter()
    for s,ins in fns.items():
        if names is not None and s not in names: continue
        n=len(ins); isl=island(ins)
        for i,(op,a,ad) in enumerate(ins):
            if isl is not None and ad>=isl: c['data']+=4; continue
            c[cls(op,a,i,n)]+=4
        c['pad:gap']+=max(0,size.get(s,4*n)-4*n)
    return c
