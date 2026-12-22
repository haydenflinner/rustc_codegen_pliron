"""dup.py DIR...: machine-outlining potential: greedy repeated-sequence savings (bytes)."""
import sys, os, re, glob, subprocess, collections
H=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,H); from lib import B, OUT
def stream(d):
    runs=[]; cur=[]
    for o in sorted(glob.glob(os.path.join(OUT,d,'o','*.o'))):
        txt=subprocess.run([B+'/llvm-objdump','-dr','--no-show-raw-insn',o],capture_output=True,text=True).stdout
        last=None
        for l in txt.splitlines():
            if re.match(r'^[0-9a-f]+ <.*>:$',l):
                if cur: runs.append(cur); cur=[]
                continue
            m=re.match(r'^\s+[0-9a-f]+:\s+(ARM64_RELOC_\S+)\s+(\S+)',l)
            if m and cur:
                op,a,_=cur[-1]; cur[-1]=(op,re.sub(r'0x[0-9a-f]+ <[^>]*>','',a)+' @'+m.group(2),True); continue
            m=re.match(r'^\s+[0-9a-f]+:\s+(\S+)\s*(.*)$',l)
            if not m: continue
            op=m.group(1); a=m.group(2).split(';')[0].strip()
            pcrel=op in ('b','cbz','cbnz','tbz','tbnz','adr','bl','br','blr') or op.startswith('b.') or (op in('ldr','ldrsw') and '[' not in a) or op=='adrp'
            illegal = bool(re.search(r'\b(x30|lr|x29|fp)\b',a)) or ('[sp' in a and ('!' in a or '], #' in a)) or (op in ('add','sub','mov') and re.match(r'(sp|x29),',a)) or op=='ret'
            if op in ('nop','udf','brk','<unknown>') or illegal or (pcrel and op not in ('bl','adrp','b')) :
                if cur: runs.append(cur); cur=[]
                continue
            cur.append((op,a,not pcrel))
        if cur: runs.append(cur); cur=[]
    # finalize: unresolved pc-rel (bl/b/adrp without reloc => intra) break runs
    out=[]
    for r in runs:
        seg=[]
        for op,a,ok in r:
            if not ok: 
                if seg: out.append(seg); seg=[]
                continue
            seg.append(op+' '+a)
        if seg: out.append(seg)
    return out
COLD=re.compile(r'panic|unwrap_failed|handle_error|_fail|expect_failed|capacity_overflow|alloc_error|Unwind_Resume|abort|error|Error|fmt')
def cold_only(segs):
    return [s for s in segs if any(x.startswith('bl ') and COLD.search(x) for x in s)]
def outline(segs, lmax=16):
    claimed=[ [False]*len(s) for s in segs]
    total=sum(len(s) for s in segs); saved=0; nfun=0; tops=[]
    for L in range(lmax,1,-1):
        occ=collections.defaultdict(list)
        for si,s in enumerate(segs):
            for i in range(len(s)-L+1):
                if any(claimed[si][i:i+L]): continue
                occ[tuple(s[i:i+L])].append((si,i))
        cands=[]
        for k,v in occ.items():
            # non-overlapping occurrences
            pick=[]; lastend={}
            for si,i in v:
                if lastend.get(si,-1)<=i: pick.append((si,i)); lastend[si]=i+L
            if len(pick)<2: continue
            tail=k[-1].startswith(('ret','b '))
            hascall=any(x.startswith(('bl ','blr')) for x in k)
            per=1+(2 if hascall and not tail else 0)
            ben=len(pick)*L-(len(pick)*per+L+(0 if tail else 1))
            if ben>0: cands.append((ben,k,pick))
        cands.sort(key=lambda c:-c[0])
        for ben,k,pick in cands:
            if any(any(claimed[si][i:i+L]) for si,i in pick): continue
            for si,i in pick: claimed[si][i:i+L]=[True]*L
            saved+=ben; nfun+=1
            if len(tops)<12 or ben>tops[-1][0]: tops.append((ben,len(pick),L,k)); tops.sort(key=lambda t:-t[0]); tops=tops[:12]
    return total, saved, nfun, tops
for d in sys.argv[1:]:
    sg=stream(d)
    tc,sc,nc,_=outline(cold_only(sg))
    t,s,n,tops=outline(sg)
    print(f"{d}: cold-only segments ({tc*4} B): saves {sc*4} B in {nc} functions")
    print(f"{d}: {t*4} B outlinable-run instrs, outlining saves {s*4} B ({100*s/t:.1f}%) in {n} functions")
    for ben,k,L,seq in tops[:6]: print(f"   save {ben*4:5} B  x{k} len {L}: {' ; '.join(seq)[:160]}")
