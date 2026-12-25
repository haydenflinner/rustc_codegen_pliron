#!/usr/bin/env python3
"""Pass-cost census from `perf script` output (instructions:u, fp callchains).

usage: perf script -i X -F period,ip,sym,dso | census.py [--leafdetail PASS]
       (TOPN=N lists N (phase, pass) rows; default 80)

The backend must be built with frame pointers (`RUSTFLAGS="-C
force-frame-pointers=yes" cargo build --release` into its own target dir)
and recorded with `perf record -e instructions:u -c N --call-graph fp`.
Stock rustc's libLLVM has no frame pointers: its samples classify only by
leaf symbol (llvmleaf.py). README.md says how the 2026-12-23 census ran.

Each sample is charged to
  phase: frontend / codegen-front (MIR->pliron) / ir-opt / lower /
         clif-pipe / cl-compile / object / llvm-mid / llvm-cg / other
  pass:  clif-pipe: the pipeline step (`pipeline::s_<name>`), '?' for the
         pipeline's own work (step cache, knob reads, gates); ir-opt: the
         pliron_ir_opt module; cl-compile: regalloc2 / isel / emit / ...
  leaf:  an infrastructure class of the leaf frame (alloc, memcpy, hash,
         vec, pliron-ir, clif-ir, ...) or 'code' when the leaf is the
         pass's own code.
--leafdetail PASS also lists the pass's leaf symbols and the inclusive
share of every function under it.
"""
import sys, re, collections

samples = []
def flush(cur):
    if cur:
        samples.append(cur)

# demangled symbol -> crate::module path
HASH = re.compile(r'::h[0-9a-f]{16}$')
def path_of(sym):
    s = HASH.sub('', sym)
    # strip generic impl prefixes: <a::b as c::d>::f -> a::b::f
    m = re.match(r'^<([^ >]+)(?: as [^>]+)?>::(.*)$', s)
    if m:
        s = m.group(1) + '::' + m.group(2)
    s = re.sub(r'<[^<>]*>', '', s)
    s = re.sub(r'<[^<>]*>', '', s)
    return s

INFRA = [
    ('alloc', re.compile(r'(^|[^a-z])(malloc|free|realloc|calloc|_rjem|je_|sdallocx|rallocx|mallocx|__rust_(alloc|dealloc|realloc)|__rdl_|alloc::alloc::|arena_|tcache_|extent_|large_|emap_|pac_|sec_|hpa_|bin_|edata_|rtree_|ecache_|eset_|psset_|base_alloc)')),
    ('memcpy', re.compile(r'(memcpy|memmove|memset|memcmp|bcmp|__memcpy|__memset|__memmove|copy_nonoverlapping)')),
    ('hash', re.compile(r'(hashbrown|HashMap|HashSet|RawTable|FxHasher|rustc_hash|foldhash|ahash|core::hash|IndexMap|indexmap|BuildHasher|::hash::)')),
    ('vec', re.compile(r'(alloc::vec::|RawVec|smallvec|SmallVec|alloc::raw_vec|Vec<|extend_trusted|spec_extend|from_iter)')),
    ('sort', re.compile(r'(core::slice::sort|::sort::|driftsort|quicksort|smallsort|insertion_sort|heapsort)')),
    ('btree', re.compile(r'(btree|BTree)')),
    ('rc/refcell', re.compile(r'(RefCell|core::cell::|alloc::rc::|Rc<|borrow_mut|try_borrow)')),
    ('kernel', re.compile(r'\[kernel|\[unknown\]')),
    ('pliron-ir', re.compile(r'^<?(pliron|pliron_llvm|pliron_derive|downcast_rs)::')),
    ('clif-ir', re.compile(r'^<?(cranelift_entity|cranelift_bforest|cranelift_codegen::ir::)')),
]

def leaf_class(sym, dso):
    for name, rx in INFRA:
        if rx.search(sym) or (name == 'alloc' and 'jemalloc' in dso):
            return name
    return 'code'

# module-path prefixes that are drivers: the pass is below them.
DRIVERS = re.compile(r'^(pliron_clif_opt::(pipeline|stepcache|lib|analysis_memo)|pliron_clif_lower::(lower::run_job|lower::fn_worker|lower::steal)|rustc_codegen_pliron::(cgupool|lib|lto|xcgu_drive)|cranelift_codegen::context::Context::(compile|optimize|compile_stencil|egraph_pass|pliron_)|std::|core::|rayon|crossbeam)')

def crate_mod(p):
    parts = p.split('::')
    if len(parts) >= 2:
        return parts[0], parts[1]
    return parts[0], ''

def classify(frames):
    """frames: list of (sym, dso) leaf first."""
    root_first = list(reversed(frames))
    paths = [path_of(s) for s, d in root_first]
    dsos = [d for s, d in root_first]
    if any('LLVM' in d for d in dsos):
        allp = ' '.join(paths)
        if re.search(r'(SelectionDAG|MachineFunction|RegAlloc|AsmPrinter|MCObjectStreamer|MCAssembler|TargetPassConfig|ISel|LiveIntervals|MachineInstr|X86|ScheduleDAG|codegen)', allp):
            ph = 'llvm-cg'
        else:
            ph = 'llvm-mid'
        pas = 'llvm?'
        for p, d in zip(paths, dsos):
            if 'LLVM' in d:
                m = re.search(r'(llvm::)?([A-Za-z0-9_]+(Pass|Impl|Legacy|Combiner|DAGISel|Allocator|Printer|Inliner))', p)
                if m:
                    pas = m.group(2); break
        if pas == 'llvm?':
            # first llvm frame that is not the pass manager
            for p, d in zip(paths, dsos):
                if 'LLVM' in d and not re.search(r'(PassManager|PassModel|LLVMRust|legacy::|runPasses|Optimize|LLVMRun|std::)', p):
                    pas = 'llvm:' + re.sub(r'\(.*$', '', p)[:40]; break
        return ph, pas
    # Our backend by its DSO name or, for a copy named otherwise
    # (`target/backends/<key>/`, a renamed .so), by its symbols.
    if not any('pliron' in d for d in dsos) and not any(
            p.startswith(('pliron', 'rustc_codegen_pliron', 'cranelift', 'regalloc2')) for p in paths):
        if any('rustc_codegen_llvm' in p for p in paths):
            return 'llvm-glue', 'rustc_codegen_llvm'
        if any('rustc_codegen_ssa' in p for p in paths):
            return 'codegen-front', 'ssa(driver)'
        return 'frontend', 'rustc'
    n = len(paths)
    def first(pred, start=0):
        for i in range(start, n):
            if pred(paths[i]):
                return i
        return -1
    # 1. CLIF pipeline
    i = first(lambda p: p.startswith('pliron_clif_opt::pipeline::run_pipeline') or p.startswith('pliron_clif_opt::pipeline::run_steps'))
    if i >= 0:
        j = first(lambda p: re.match(r'pliron_clif_opt::pipeline::s_\w+$', p) is not None, i)
        if j >= 0:
            return 'clif-pipe', paths[j].rsplit('::s_', 1)[1]
        j = first(lambda p: (p.startswith('pliron_clif_opt::') or p.startswith('cranelift_codegen::')) and not DRIVERS.match(p) and not p.startswith('cranelift_codegen::context'), i)
        if j >= 0:
            c, m = crate_mod(paths[j])
            return 'clif-pipe', ('cl:' if c != 'pliron_clif_opt' else '') + m
        return 'clif-pipe', '?'
    # 2. Cranelift compile path
    i = first(lambda p: p.startswith('cranelift_codegen::') or p.startswith('regalloc2::'))
    if i >= 0:
        rest = paths[i:]
        def has(rx):
            return any(re.search(rx, p) for p in rest)
        if has(r'^regalloc2::'):
            return 'cl-compile', 'regalloc2'
        if has(r'^cranelift_codegen::machinst::lower::'):
            return 'cl-compile', 'isel(lower)'
        if has(r'^cranelift_codegen::machinst::(vcode::VCode.*emit|buffer)|::emit'):
            return 'cl-compile', 'emit'
        if has(r'^cranelift_codegen::egraph|^cranelift_codegen::opts'):
            return 'cl-compile', 'egraph'
        if has(r'^cranelift_codegen::machinst::(blockorder|lower|vcode)'):
            return 'cl-compile', 'vcode'
        j = first(lambda p: not p.startswith('cranelift_codegen::context') and not p.startswith('cranelift_codegen::isa') and not p.startswith('cranelift_codegen::machinst::compile') and not p.startswith('std::') and not p.startswith('core::') and not p.startswith('alloc::'), i)
        if j < 0: j = i
        c, m = crate_mod(paths[j])
        if c == 'cranelift_codegen':
            return 'cl-compile', m
        return 'cl-compile', c
    # 3. IR passes
    i = first(lambda p: p.startswith('pliron_ir_opt::'))
    if i >= 0 and first(lambda p: 'cgupool::iropt' in p or 'cgupool::finish_pre' in p) >= 0:
        return 'ir-opt', crate_mod(paths[i])[1]
    i = first(lambda p: re.search(r'cgupool::(iropt_head|iropt_tail|finish_pre)', p) is not None)
    if i >= 0:
        stage = re.search(r'cgupool::(\w+)', paths[i]).group(1)
        j = first(lambda p: (p.startswith('rustc_codegen_pliron::') or p.startswith('pliron')) and not DRIVERS.match(p), i + 1)
        if j >= 0:
            c, m = crate_mod(paths[j])
            return 'ir-opt', stage + ':' + ('rcp::' if c == 'rustc_codegen_pliron' else c + '::') + m
        return 'ir-opt', stage
    # 4. object
    i = first(lambda p: crate_mod(p)[0] in ('cranelift_object', 'object') or re.match(r'pliron_clif_lower::(eh|objmerge|dwarf)', p) is not None)
    if i >= 0:
        c, m = crate_mod(paths[i])
        return 'object', (m if c == 'pliron_clif_lower' else c)
    # 5. lowering pliron -> CLIF
    i = first(lambda p: p.startswith('pliron_clif_lower::'))
    if i >= 0:
        # deepest lower module frame gives the activity
        js = [k for k in range(i, n) if paths[k].startswith('pliron_clif_lower::')]
        p = paths[js[-1]]
        return 'lower', p.split('::')[1] + '::' + (p.split('::')[2] if len(p.split('::')) > 2 else '')
    # 6. front: MIR -> pliron
    i = first(lambda p: p.startswith('rustc_codegen_pliron::') and not DRIVERS.match(p) and not p.startswith('rustc_codegen_pliron::PlironCodegenBackend'))
    if i >= 0:
        c, m = crate_mod(paths[i])
        if m in ('module_codegen', 'build_one_module'):
            j = first(lambda p: p.startswith('rustc_codegen_pliron::') and crate_mod(p)[1] not in ('module_codegen', 'build_one_module', 'PlironCodegenBackend') and not DRIVERS.match(p), i + 1)
            if j >= 0:
                m = crate_mod(paths[j])[1]
            else:
                j = first(lambda p: p.startswith('rustc_codegen_ssa::mir'), i)
                m = 'ssa-mir' if j >= 0 else 'module_codegen'
        return 'codegen-front', m
    if any('rustc_codegen_ssa' in p for p in paths):
        return 'codegen-front', 'ssa'
    return 'pliron-other', '?'

def main():
    leafdetail = None
    if '--leafdetail' in sys.argv:
        leafdetail = sys.argv[sys.argv.index('--leafdetail') + 1]
    cur = None
    tot = collections.Counter(); byphase = collections.Counter(); bypass = collections.Counter()
    leafc = collections.defaultdict(collections.Counter)
    leafsyms = collections.Counter(); incl = collections.Counter(); passtot = [0]
    phase_leaf = collections.defaultdict(collections.Counter)
    n = 0
    def account(s):
        nonlocal n
        period, frames = s
        if not frames:
            return
        ph, pa = classify(frames)
        lc = leaf_class(frames[0][0], frames[0][1])
        byphase[ph] += period
        bypass[(ph, pa)] += period
        leafc[(ph, pa)][lc] += period
        phase_leaf[ph][lc] += period
        tot['all'] += period
        if leafdetail and pa == leafdetail:
            leafsyms[path_of(frames[0][0])[:120]] += period
            for f in set(path_of(s)[:110] for s, d in frames):
                incl[f] += period
            passtot[0] += period
        n += 1
    for line in sys.stdin:
        if not line.strip():
            if cur:
                account(cur)
            cur = None
            continue
        if not line.startswith('\t'):
            if cur:
                account(cur)
            m = re.search(r'(\d+)\s', line)
            # header: "<period> ..." ; take the first integer field as period
            parts = line.split()
            period = 1
            for x in parts:
                if x.isdigit():
                    period = int(x); break
            cur = (period, [])
            # perf -F period,ip,sym,dso without -g puts frame on header line
            m2 = re.match(r'\s*\d+\s+([0-9a-f]+)\s+(.*)\s+\((.*)\)\s*$', line)
            if m2:
                cur[1].append((m2.group(2), m2.group(3)))
            continue
        m = re.match(r'\s+([0-9a-f]+)\s+(.*?)\s+\((.*)\)\s*$', line)
        if m and cur is not None:
            sym = re.sub(r'\+0x[0-9a-f]+$', '', m.group(2))
            cur[1].append((sym, m.group(3)))
    if cur:
        account(cur)
    T = tot['all'] or 1
    print(f'samples {n}, total {T/1e9:.1f}G')
    print('\n## phases')
    for ph, v in byphase.most_common():
        lc = phase_leaf[ph]
        mix = ' '.join(f'{k}:{100*x/v:.0f}' for k, x in lc.most_common(6))
        print(f'{ph:14s} {v/1e9:8.1f}G {100*v/T:5.1f}%   leaf mix: {mix}')
    be = [(k, v) for k, v in bypass.most_common() if k[0] not in ('frontend',)]
    B = sum(v for k, v in be) or 1
    print(f'\n## backend {B/1e9:.1f}G, {len(be)} (phase,pass) buckets')
    acc = 0; marks = [0.25, 0.5, 0.75, 0.9]; out = []
    for i, (k, v) in enumerate(be):
        acc += v
        while marks and acc >= marks[0] * B:
            out.append(f'{int(marks.pop(0)*100)}%:{i+1}')
    print('buckets to reach', ' '.join(out))
    for ph in byphase:
        if ph == 'frontend': continue
        items = sorted((v for k, v in bypass.items() if k[0] == ph), reverse=True)
        P = sum(items) or 1; acc = 0; o = []; mk = [0.5, 0.8]
        for i, v in enumerate(items):
            acc += v
            while mk and acc >= mk[0] * P:
                o.append(f'{int(mk.pop(0)*100)}%:{i+1}')
        print(f'  {ph:14s} {len(items):4d} buckets, top1 {100*items[0]/P:4.1f}%, {" ".join(o)}')
    fam = collections.Counter()
    for (ph, pa), v in bypass.items():
        if ph == 'clif-pipe':
            f = re.sub(r'(\d+|_late|_post_iv|_latch|_scan|_reuse|_rnn_cd)$', '', pa)
            f = re.sub(r'^(jtround|jtvec)$', 'jumpthread', f)
            f = re.sub(r'\d+$', '', f)
            fam[f] += v
    F = sum(fam.values()) or 1
    print('\n## clif-pipe families (top 30)')
    acc = 0
    for i, (f, v) in enumerate(fam.most_common(30)):
        acc += v
        print(f'{f:20s} {v/1e9:7.2f}G {100*v/F:5.1f}% cum {100*acc/F:5.1f}%')
    print('\n## passes (top 80)')
    for (ph, pa), v in bypass.most_common(int(__import__("os").environ.get("TOPN","80"))):
        lc = leafc[(ph, pa)]
        mix = ' '.join(f'{k}:{100*x/v:.0f}' for k, x in lc.most_common(5))
        print(f'{ph:13s} {pa[:34]:34s} {v/1e9:7.2f}G {100*v/T:5.2f}%  {mix}')
    if leafdetail:
        print(f'\n## leaves of {leafdetail}')
        for s, v in leafsyms.most_common(30):
            print(f'{v/1e9:7.2f}G {s}')
        print(f'\n## inclusive frames of {leafdetail} (total {passtot[0]/1e9:.2f}G)')
        for s, v in incl.most_common(45):
            print(f'{v/1e9:7.2f}G {100*v/max(passtot[0],1):5.1f}% {s}')

main()
