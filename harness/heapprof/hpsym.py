#!/usr/bin/env python3
"""Symbolize a heapprof .prof (libhprof.dylib output) and attribute its peak live heap.

usage: hpsym.py PROF [--top N] [--outer]
  by innermost owning subsystem: the first non-allocator frame, tagged by crate
  top sites: that frame's function
  --outer: by outermost backend subsystem on the stack (which phase holds it)
Symbols are cached in PROF.sym.json; Rust names are demangled with dm/ (built on first use).
"""
import sys, subprocess, bisect, re, collections, json, os
prof = sys.argv[1]; top = 40
args = sys.argv[2:]
if '--top' in args: top = int(args[args.index('--top')+1])
imgs, stacks, head = [], [], ''
for ln in open(prof):
    if ln.startswith('PEAK'): head = ln.strip()
    elif ln.startswith('IMG'):
        _, a, p = ln.split(' ', 2); imgs.append((int(a, 16), p.strip()))
    elif ln.startswith('S '):
        t = ln.split(); stacks.append((int(t[1]), [int(x, 16) for x in t[2:]]))
imgs.sort(); bases = [a for a, _ in imgs]
cache_f = prof + '.sym.json'
sym = json.load(open(cache_f)) if os.path.exists(cache_f) else {}
need = collections.defaultdict(set)
for _, fr in stacks:
    for a in fr:
        if str(a) in sym: continue
        i = bisect.bisect_right(bases, a) - 1
        if i >= 0: need[i].add(a)
for i, addrs in need.items():
    base, path = imgs[i]; addrs = sorted(addrs)
    for k in range(0, len(addrs), 2000):
        chunk = addrs[k:k+2000]
        out = subprocess.run(['atos', '-o', path, '-l', hex(base)] + [hex(a - 1) for a in chunk], capture_output=True, text=True).stdout.splitlines()
        for a, s in zip(chunk, out):
            s = re.sub(r' \(in [^)]*\)', '', s); s = re.sub(r' \+ \d+$', '', s)
            sym[str(a)] = os.path.basename(path).split('-')[0].split('.')[0] + '!' + s
HERE = os.path.dirname(os.path.abspath(__file__))
TD = os.path.join(HERE, '..', '..', 'target', 'heapprof')
DM = os.path.join(TD, 'release', 'heapprof-dm')
if not os.path.exists(DM):
    subprocess.run(['cargo', 'build', '--release', '-q', '--offline', '--manifest-path', os.path.join(HERE, 'dm', 'Cargo.toml'), '--target-dir', TD], check=True)
keys = [k for k, v in sym.items() if '!_R' in v or '!_ZN' in v]
if keys:
    inp = '\n'.join(sym[k].partition('!')[2] for k in keys) + '\n'
    outl = subprocess.run([DM], input=inp, capture_output=True, text=True).stdout.splitlines()
    for k, d in zip(keys, outl): sym[k] = sym[k].partition('!')[0] + '!' + d
json.dump(sym, open(cache_f, 'w'))
ALLOC = re.compile(r'(^libhprof|libsystem_malloc|^alloc::|<alloc::|core::ptr::|hashbrown::raw|hashbrown::map::HashMap.*::(insert|reserve|entry)|indexmap::.*::(insert|push|reserve)|::reserve|::push|::grow|::with_capacity|::clone|__rust_|_rdl_|::from_iter|::extend|::to_vec|smallvec::.*::(push|try_grow|grow|reserve|insert|extend)|::collect|::spec_|Vec<.*>::|RawVec|::allocate|rustc_arena|::alloc_from_iter|core::iter|thin_vec|::resize|::insert|::entry|\bdo_alloc|VecDeque|::new_uninitialized|::fallible_with_capacity|cranelift_entity::.*::(push|resize|grow|resize_for_index_mut|index_mut))')
def owner(s):
    lib, _, f = s.partition('!')
    if lib == 'libLLVM': return 'LLVM'
    m = re.match(r'[<&]*(?:impl )?(\w+)::', f.lstrip('<'))
    return m.group(1) if m else f[:40]
TAG = [('regalloc2', 'regalloc2'), ('cranelift_codegen', 'cranelift'), ('cranelift_', 'cranelift'), ('pliron_clif_opt', 'clif-opt'),
       ('pliron_clif_lower', 'clif-lower'), ('pliron_ir_opt', 'ir-opt'), ('waffle', 'waffle'), ('object::', 'object'),
       ('rustc_codegen_pliron', 'glue'), ('pliron::', 'pliron-ir'), ('pliron_', 'pliron-misc'), ('libLLVM', 'LLVM'),
       ('rustc_codegen_llvm', 'cg_llvm'), ('rustc_codegen_ssa', 'cg_ssa'), ('rustc_', 'rustc')]
def cat(fr):
    names = [sym.get(str(a), '?') for a in fr]
    for n in names:   # innermost first; first frame that belongs to a backend subsystem
        if ALLOC.search(n.partition('!')[2]) or n.startswith(('libhprof', 'libsystem')): continue
        for k, t in TAG:
            if k in n: return t, n
        return 'other', n
    return 'alloc?', names[0] if names else '?'
tot = sum(w for w, _ in stacks); print(head, f'stacks={len(stacks)} sampled={tot>>20}MiB')
bycat = collections.Counter(); bysite = collections.Counter(); site_cat = {}
# a coarser 'subsystem' = outermost backend subsystem on stack (which phase holds it)
for w, fr in stacks:
    c, n = cat(fr); bycat[c] += w; s = n.partition('!')[2]; bysite[s] += w; site_cat[s] = c
print('\n== by innermost owning subsystem (MiB)')
for c, w in bycat.most_common(): print(f'  {w/2**20:8.1f}  {c}')
print(f'\n== top {top} sites')
for s, w in bysite.most_common(top): print(f'  {w/2**20:7.1f}  [{site_cat[s]}] {s[:150]}')
if '--outer' in args:
    OUT = collections.Counter()
    for w, fr in stacks:
        names = [sym.get(str(a), '?') for a in fr]; t = 'none'
        for n in reversed(names):
            for k, tg in TAG:
                if k in n and tg not in ('rustc',): t = tg; break
            if t != 'none': break
        OUT[t] += w
    print('\n== by outermost backend subsystem (MiB)')
    for c, w in OUT.most_common(): print(f'  {w/2**20:8.1f}  {c}')
