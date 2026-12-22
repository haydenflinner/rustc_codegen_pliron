#!/usr/bin/env -S python3 -I
"""Is a native delta within what code placement alone does?

  harness/placement.py heldout PROG[,PROG..]|all [--cand NAME:K=V,..]... [--copies K]
                       [--no-exact] [--no-cycles] [--rounds N] [--keep]
  harness/placement.py kernels FILTER [--cand NAME:K=V,..]... [--copies K] [--rounds N]

The native counterpart of `bench/wasm/run.mjs --perturb=N`. A change that
moves code moves loop heads relative to 16- and 64-byte lines: the
emitter's loop pads (executed `nop`s on a loop's fall-through entry) grow
or shrink, and loops cross other fetch lines. Callgrind counts the `nop`s
as instructions and the core's cycles follow the lines, so a candidate's
small loss can be placement and not worse code.

Copies. Copy 0 is the build as it is. Copy i > 0 sets
`PLIRON_PLACE_PHASE=P_i` (vendored Cranelift; a measurement aid, 0 = off):
every function starts P_i bytes past a 64-byte line behind a pad that is
never executed, and the emitter aligns loop heads, the 64-byte loop rule
and constants for those real addresses. The code is the default's, laid
out as if P_i bytes of code preceded it. P_i walks 36, 24, 12, 48, 20, 56,
44 (every residue mod 16 by copy 4). For cycles the copy is also relinked
under a random function order (seed i: ld64 `-order_file`, the same
objects), which moves every function's page and set bits.

  heldout   The held-out programs (`bench/heldout/run.py`).
            Exact: each copy is built for aarch64-linux-musl and run once
            under callgrind with `--dump-instr=yes` (docker, as `irdiff.py`);
            every executed instruction is classified from its encoding:
            `nop`, jump (`b`, `br`), conditional branch, call, return, load,
            store, other. A phase changes only `nop`s (the table checks it:
            the non-`nop` spread over copies must be 0). A candidate's delta
            is split the same way: `+23.3k, of which -1.2k nop` is direct
            evidence. Cycles: the macOS build of each copy (`ab.py`'s build
            cache) timed `--rounds` times interleaved under `/usr/bin/time -l`.
  kernels   The native kernels (`bench/run.sh`), each copy built with the
            keyed backend path. Per kernel: retired instructions and
            cycles per op at a fixed iteration count (`-benchtime Nx` and
            2N under `/usr/bin/time -l`, the difference over N cancels
            setup; the smallest of `--tries` runs). Counters barely move
            with the machine's load, wall time does: `--wall` adds
            `--rounds` interleaved `-benchtime` epochs. No `nop` split.

`--cand NAME:K=V,..` (repeatable) builds the same copies with that
environment. Verdict per program and kernel: the base's range over its
copies (min..max against the base's median) and the candidate's median
over its copies against the base's median. A candidate median inside the
base's range is placement; outside it is a real effect. Instructions are
judged without placement by the non-`nop` delta, which no copy moves.

Builds are cached by a stamp of their environment and the backend dylib.
Exact builds (`target/heldout/ir-pliron-pl-*`) are deleted after their
callgrind summary is written (`--keep` keeps them); summaries stay in
`target/placement/`. `--clean` deletes this tool's macOS build
directories (`target/heldout/ab-pl*`) afterwards.
"""
import argparse, collections, gzip, hashlib, importlib.util, json, os, random, re, shlex, shutil, \
    statistics, struct, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
HELD = os.path.join(ROOT, "bench", "heldout")
PHASES = [0, 36, 24, 12, 48, 20, 56, 44]


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


run = load(os.path.join(HELD, "run.py"), "run")
elftext = load(os.path.join(HERE, "elftext.py"), "elftext")
CLASSES, klass, Text = elftext.CLASSES, elftext.klass, elftext.Text
OUT = os.path.join(ROOT, "target", "placement")
DYLIB = os.path.join(ROOT, "target", "release", run.DYLIB)


def log(msg):
    print(msg, file=sys.stderr, flush=True)


# --------------------------------------------------------------------------
# Callgrind (exact counts) of one build.

def callgrind_summary(prog, exe, out_json):
    """Run `exe` once under callgrind; write {total, classes, fns} to out_json."""
    irdiff = load(os.path.join(HELD, "irdiff.py"), "irdiff")
    irdiff.ensure_image()
    tmpd = os.path.join(OUT, "cg-tmp")
    os.makedirs(tmpd, exist_ok=True)
    name = os.path.basename(out_json).replace(".json", ".callgrind")
    raw = os.path.join(tmpd, name)
    if os.path.exists(raw):
        os.remove(raw)
    cmd = ["docker", "run", "--rm",
           "-v", f"{run.src_dir(prog)}:/src:ro", "-v", f"{os.path.dirname(exe)}:/exe:ro", "-v", f"{tmpd}:/out",
           "-w", "/src", irdiff.IMAGE,
           # Written inside the container and copied out: valgrind sometimes
           # cannot open its output file on the bind mount (docker desktop /
           # OrbStack; irdiff.py does the same).
           "sh", "-c",
           f"valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out "
           f"--dump-instr=yes --dump-line=no --compress-strings=no --compress-pos=no "
           f"/exe/{os.path.basename(exe)} >/dev/null 2>/tmp/vg.err; rc=$?; "
           f"cp /tmp/cg.out /out/{name} || {{ tail -20 /tmp/vg.err >&2; exit 1; }}; "
           f"[ $rc = 0 ] || tail -20 /tmp/vg.err >&2; exit $rc"]
    # One retry: a callgrind run killed from outside (memory pressure on a
    # busy machine) is not a result.
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(raw):
        r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(raw):
        sys.exit(f"placement: callgrind failed for {exe}:\n{r.stderr[-2000:]}")
    text = Text(exe)
    per_addr, _ = elftext.callgrind_instr(raw)
    os.remove(raw)
    classes = collections.Counter()
    fns = collections.defaultdict(collections.Counter)
    unknown = 0
    for addr, n in per_addr.items():
        w = text.word(addr)
        k = klass(w) if w is not None else "other"
        if w is None:
            unknown += n
        classes[k] += n
        fns[text.sym(addr)][k] += n
    dm = irdiff.demangle(set(fns))
    merged = collections.defaultdict(collections.Counter)
    for f, cnt in fns.items():
        merged[irdiff.norm_fn(dm.get(f, f))].update(cnt)
    res = {"total": sum(classes.values()), "classes": dict(classes), "unmapped": unknown,
           "fns": {f: dict(c) for f, c in merged.items()}}
    json.dump(res, open(out_json, "w"))
    return res


def env_of(spec):
    return dict(kv.split("=", 1) for kv in spec.split(",") if kv)


def stamp_of(env, extra=""):
    st = os.stat(DYLIB)
    return hashlib.sha1(repr((sorted(env.items()), st.st_mtime, st.st_size, extra)).encode()).hexdigest()[:12]


def exact_copy(prog, binary, label, env, phase, keep):
    """Callgrind summary of one copy (cached)."""
    irdiff = load(os.path.join(HELD, "irdiff.py"), "irdiff")
    e = dict(env)
    if phase:
        e["PLIRON_PLACE_PHASE"] = str(phase)
    key = stamp_of(e, prog)
    os.makedirs(os.path.join(OUT, "exact"), exist_ok=True)
    out = os.path.join(OUT, "exact", f"{prog}.{label}.p{phase}.{key}.json")
    if os.path.exists(out):
        return json.load(open(out))
    tag = f"pl-{label}-p{phase}"
    t0 = time.time()
    exe = irdiff.build(prog, binary, "pliron", DYLIB, e, False, tag)
    log(f"  exact {prog} {label} p{phase}: built in {time.time() - t0:.0f}s")
    t0 = time.time()
    res = callgrind_summary(prog, exe, out)
    log(f"  exact {prog} {label} p{phase}: callgrind {time.time() - t0:.0f}s, {res['total']} instructions")
    if not keep:
        shutil.rmtree(os.path.join(run.OUT, f"ir-pliron-{tag}"), ignore_errors=True)
    return res


# --------------------------------------------------------------------------
# macOS builds and cycles.

def relink(prog, binary, d, env, seed):
    """The macOS build in target/heldout/<d>/<prog> relinked under function order `seed`."""
    tdir = os.path.join(run.OUT, d, prog)
    base = os.path.join(tdir, "release", binary)
    out_dir = os.path.join(tdir, f"order{seed}")
    exe = os.path.join(out_dir, binary)
    if os.path.exists(exe) and os.path.getmtime(exe) > os.path.getmtime(base):
        return exe
    src = os.path.join(run.src_dir(prog), run.CRATE)
    run.sh(["cargo", "clean", "-p", "benchmark", "--release", "--target-dir", tdir], cwd=src, env=env)
    r = run.sh(["cargo", "rustc", "--release", "--bin", binary, "--target-dir", tdir,
                "--config", f'patch.crates-io.sightglass-api.path="{run.SHIM}"',
                "--", "--print", "link-args", "-C", "save-temps"], cwd=src, env=env)
    cmd = [l for l in r.stdout.splitlines() if l.strip()]
    if r.returncode != 0 or not cmd:
        log(f"  {prog}: {d}: no link command; order {seed} skipped")
        return base
    args = shlex.split(cmd[-1])
    nm = run.sh(["nm", "-n", "--defined-only", base]).stdout.split("\n")
    syms = [l.split()[2] for l in nm if len(l.split()) == 3 and l.split()[1] in ("t", "T")]
    random.Random(seed).shuffle(syms)
    os.makedirs(out_dir, exist_ok=True)
    with open(os.path.join(out_dir, "order.txt"), "w") as f:
        f.write("\n".join(syms) + "\n")
    args[args.index("-o") + 1] = exe
    args.append(f"-Wl,-order_file,{os.path.join(out_dir, 'order.txt')}")
    if run.sh(args).returncode != 0:
        log(f"  {prog}: {d}: relink under order {seed} failed")
        return base
    return exe


def mac_copy(prog, binary, label, env, phase, idx):
    ab = load(os.path.join(HELD, "ab.py"), "ab")
    e = dict(env)
    if phase:
        e["PLIRON_PLACE_PHASE"] = str(phase)
    spec = f"pl{label}-p{phase}:" + ",".join(f"{k}={v}" for k, v in sorted(e.items()))
    d, envd, _ = ab.side_env(prog, spec, DYLIB)
    exe = ab.ensure(prog, binary, spec, DYLIB)
    if idx > 0 and sys.platform == "darwin":
        exe = relink(prog, binary, d, envd, idx)
    return exe


def ensure_src(prog):
    dst = run.src_dir(prog)
    if os.path.isdir(os.path.join(dst, run.CRATE)):
        return
    upd = next(u for n, _, u in run.BENCHES if n == prog)
    shutil.copytree(os.path.join(run.SG, prog), dst, ignore=shutil.ignore_patterns("target", "*.wasm"))
    env = dict(os.environ, RUSTUP_TOOLCHAIN=run.TOOLCHAIN)
    for c in upd:
        run.sh(["cargo", "update", "-q", "-p", c], cwd=os.path.join(dst, run.CRATE), env=env)


# --------------------------------------------------------------------------
# Reporting.

def rng(vals, ref):
    """min..max of vals as % of ref."""
    return f"[{100 * (min(vals) / ref - 1):+.2f}..{100 * (max(vals) / ref - 1):+.2f}]"


def verdict(base_vals, cand_vals):
    """Real only when each side's median lies outside the other's range
    over copies (a candidate median just past the base's few copies is
    not evidence on its own)."""
    bm, cm = statistics.median(base_vals), statistics.median(cand_vals)
    apart = not (min(base_vals) <= cm <= max(base_vals)) and not (min(cand_vals) <= bm <= max(cand_vals))
    return bm, cm, ("REAL loss" if cm > bm else "REAL win") if apart else "placement"


def paired_stats(base_vals, cand_vals):
    """Phase-paired statistics comparing cand[i] vs base[i] at identical
    PLIRON_PLACE_PHASE layouts. Returns dict with median %, deterministic
    bootstrap 95% CI, exact two-sided sign-flip p-value (for n<=12), and
    approximate 80%-power MDE (%)."""
    n = min(len(base_vals), len(cand_vals))
    if n == 0:
        return None
    deltas = [cand_vals[i] - base_vals[i] for i in range(n)]
    pcts = [100.0 * (cand_vals[i] / base_vals[i] - 1.0) for i in range(n) if base_vals[i]]
    if not pcts:
        return None
    med_d = statistics.median(deltas)
    med_pct = statistics.median(pcts)
    # Exact two-sided sign-flip permutation test on paired deltas.
    nonzero = [d for d in deltas if d != 0]
    m = len(nonzero)
    if m == 0:
        pval = 1.0
    elif m <= 12:
        obs = abs(sum(nonzero))
        ge = 0
        for mask in range(1 << m):
            s = sum(nonzero[j] if (mask >> j) & 1 else -nonzero[j] for j in range(m))
            if abs(s) >= obs - 1e-12:
                ge += 1
        pval = ge / (1 << m)
    else:
        rng_p = random.Random(0)
        obs = abs(sum(nonzero))
        ge = 0
        for _ in range(4096):
            s = sum(d if rng_p.getrandbits(1) else -d for d in nonzero)
            if abs(s) >= obs - 1e-12:
                ge += 1
        pval = ge / 4096.0
    # Deterministic bootstrap 95% CI on the median paired % delta.
    if len(pcts) >= 2:
        rng_b = random.Random(0)
        boots = sorted(statistics.median(rng_b.choices(pcts, k=len(pcts))) for _ in range(2000))
        ci_lo, ci_hi = boots[50], boots[1950]
        sd = statistics.stdev(pcts)
        mde = 2.8 * sd / (len(pcts) ** 0.5)
    else:
        ci_lo = ci_hi = med_pct
        mde = 0.0
    return {"n": n, "med_delta": med_d, "med_pct": med_pct, "ci95": [ci_lo, ci_hi], "p": pval, "mde_pct": mde}


def fmt_paired(ps, unit="%"):
    if not ps:
        return ""
    return (f"paired {ps['med_pct']:+.3f}{unit} [{ps['ci95'][0]:+.3f}..{ps['ci95'][1]:+.3f}]"
            f" p={ps['p']:.4f} (n={ps['n']}, MDE~{ps['mde_pct']:.3f}{unit})")


def report_exact(prog, labels, ex, phases, top):
    base = ex["base"]
    tot = [r["total"] for r in base]
    nop = [r["classes"].get("nop", 0) for r in base]
    real = [t - n for t, n in zip(tot, nop)]
    print(f"\n{prog}: exact instructions (callgrind), {len(base)} copies, phases {phases}")
    print(f"  base   total {tot[0]}  range over copies {rng(tot, statistics.median(tot))}"
          f" ({min(tot) - tot[0]:+d}..{max(tot) - tot[0]:+d} vs copy 0)  nops {min(nop)}..{max(nop)}"
          f"  non-nop spread {max(real) - min(real)}")
    out = {"base": {"total": tot, "nop": nop}}
    for lab in labels[1:]:
        c = ex[lab]
        ct = [r["total"] for r in c]
        cn = [r["classes"].get("nop", 0) for r in c]
        bm, cm, v = verdict(tot, ct)
        d0 = {k: c[0]["classes"].get(k, 0) - base[0]["classes"].get(k, 0) for k in CLASSES}
        creal = [a - b for a, b in zip(ct, cn)]
        realmed = statistics.median(creal) - statistics.median(real)
        # The non-nop count moves with placement only through data
        # addresses (a longer .text shifts .rodata: memcpy/memchr paths);
        # beyond the base's own spread it is the candidate's code.
        noise = max(real) - min(real)
        vr = "noise" if abs(realmed) <= noise else ("REAL loss" if realmed > 0 else "REAL win")
        print(f"  {lab:<10} copy-0 delta {ct[0] - tot[0]:+d} ({100 * (ct[0] / tot[0] - 1):+.3f}%), of which nop {d0['nop']:+d},"
              f" non-nop {ct[0] - tot[0] - d0['nop']:+d}")
        print(f"  {'':<10} by class: " + "  ".join(f"{k} {d0[k]:+d}" for k in CLASSES if d0[k]))
        print(f"  {'':<10} total: median over copies {100 * (cm / bm - 1):+.3f}% (base range {rng(tot, bm)}) -> {v}")
        ps_tot = paired_stats(tot, ct)
        ps_real = paired_stats(real, creal)
        if ps_tot:
            print(f"  {'':<10} {fmt_paired(ps_tot)} | non-nop {fmt_paired(ps_real)}")
        print(f"  {'':<10} non-nop: median {realmed:+.0f} ({100 * realmed / bm:+.3f}%), base spread {noise} -> {vr}")
        # Where: functions by non-nop and by nop delta, copy 0.
        bf, cf = base[0]["fns"], c[0]["fns"]
        rows = []
        for f in set(bf) | set(cf):
            b, k = bf.get(f, {}), cf.get(f, {})
            dn = k.get("nop", 0) - b.get("nop", 0)
            dt = sum(k.values()) - sum(b.values())
            rows.append((dt - dn, dn, f))
        print(f"  {'':<10} functions, copy 0 (non-nop delta, nop delta):")
        for dr, dn, f in sorted(rows, key=lambda r: -abs(r[0]) - abs(r[1]))[:top]:
            print(f"  {'':<12}{dr:+10d} {dn:+9d}  {f[:100]}")
        out[lab] = {"total": ct, "nop": cn, "verdict": v, "verdict_nonnop": vr, "copy0_classes": d0,
                    "median_pct": 100 * (cm / bm - 1), "nonnop_median": realmed,
                    "paired_total": ps_tot, "paired_nonnop": ps_real}
    return out


def report_cycles(prog, labels, cyc):
    print(f"\n{prog}: macOS cycles and retired instructions (medians per copy)")
    out = {}
    base_c = [m[2] for m in cyc["base"]]
    base_i = [m[1] for m in cyc["base"]]
    print(f"  base   cycles copy 0 {base_c[0] / 1e6:.1f}M  range over copies {rng(base_c, statistics.median(base_c))}"
          f"   instructions range {rng(base_i, statistics.median(base_i))}")
    out["base"] = {"cycles": base_c, "instructions": base_i}
    for lab in labels[1:]:
        cc = [m[2] for m in cyc[lab]]
        ci = [m[1] for m in cyc[lab]]
        bm, cm, v = verdict(base_c, cc)
        bi, cim, vi = verdict(base_i, ci)
        # Instructions: placement moves the count only through nops, so the
        # range decides; on cycles a loaded machine widens it.
        ps_c = paired_stats(base_c, cc)
        ps_i = paired_stats(base_i, ci)
        print(f"  {lab:<10} cycles: copy 0 {100 * (cc[0] / base_c[0] - 1):+.2f}%, median over copies {100 * (cm / bm - 1):+.2f}%"
              f" (own range {rng(cc, cm)}) -> {v};  instructions median {100 * (cim / bi - 1):+.3f}% -> {vi}")
        if ps_c or ps_i:
            print(f"  {'':<10} cycles {fmt_paired(ps_c)};  instructions {fmt_paired(ps_i)}")
        out[lab] = {"cycles": cc, "instructions": ci, "verdict": v, "median_pct": 100 * (cm / bm - 1),
                    "paired_cycles": ps_c, "paired_instructions": ps_i}
    return out


# --------------------------------------------------------------------------

def heldout(a):
    ab = load(os.path.join(HELD, "ab.py"), "ab")
    progs = [n for n, _, _ in run.BENCHES] if a.progs == "all" else a.progs.split(",")
    phases = PHASES[:a.copies]
    labels = ["base"] + [c.split(":", 1)[0] for c in a.cand]
    envs = {"base": env_of(a.base)}
    for c in a.cand:
        n, _, kv = c.partition(":")
        envs[n] = dict(envs["base"], **env_of(kv))
    results = {}
    for prog in progs:
        binary = next(b for n, b, _ in run.BENCHES if n == prog)
        ensure_src(prog)
        res = {}
        if a.exact:
            ex = {lab: [exact_copy(prog, binary, lab, envs[lab], p, a.keep) for p in phases] for lab in labels}
            res["exact"] = report_exact(prog, labels, ex, phases, a.top)
        if a.cycles:
            exes = {lab: [mac_copy(prog, binary, lab, envs[lab], p, i) for i, p in enumerate(phases)] for lab in labels}
            cells = [(lab, i) for lab in labels for i in range(len(phases))]
            data = collections.defaultdict(list)
            for r in range(a.rounds):
                order = cells if r % 2 == 0 else cells[::-1]
                for cell in order:
                    data[cell].append(ab.once(prog, exes[cell[0]][cell[1]]))
            cyc = {lab: [[STAT[a.stat]([x[j] for x in data[(lab, i)]]) for j in range(3)]
                         for i in range(len(phases))] for lab in labels}
            res["cycles"] = report_cycles(prog, labels, cyc)
        sys.stdout.flush()
        results[prog] = res
        os.makedirs(OUT, exist_ok=True)
        json.dump(res, open(os.path.join(OUT, f"{prog}.{'-'.join(labels)}.json"), "w"), indent=1)
    if a.clean:
        for d in os.listdir(run.OUT):
            if d.startswith("ab-pl"):
                shutil.rmtree(os.path.join(run.OUT, d), ignore_errors=True)


# --------------------------------------------------------------------------
# Kernels.

def kernel_bin(label, env, phase, seed):
    """Build the bench target with the backend under env (+ phase, + order seed)."""
    e = dict(env)
    if phase:
        e["PLIRON_PLACE_PHASE"] = str(phase)
    kdir = os.path.join(OUT, "kernels")
    os.makedirs(kdir, exist_ok=True)
    key = stamp_of(e, f"seed{seed}")
    final = os.path.join(kdir, f"{label}-p{phase}-s{seed}-{key}")
    if os.path.exists(final):
        return final
    bp = load(os.path.join(HERE, "backend_path.py"), "backend_path")
    benv = dict(os.environ, **e)
    be = bp.backend_path(dylib=DYLIB, env=benv)

    def build(extra):
        cmd = ["cargo", "rustc", "-p", "pliron-bench", "--bench", "kernels", "--profile", "bench",
               "--message-format", "json-render-diagnostics", "--", "-Z", f"codegen-backend={be}"] + extra
        r = subprocess.run(cmd, cwd=ROOT, env=benv, capture_output=True, text=True)
        exe = ""
        for line in r.stdout.splitlines():
            try:
                m = json.loads(line)
            except ValueError:
                continue
            if m.get("reason") == "compiler-artifact" and m.get("executable"):
                exe = m["executable"]
        if r.returncode != 0 or not exe:
            sys.exit(f"placement: kernel build failed ({label} p{phase}):\n{r.stderr[-3000:]}")
        return exe

    exe = build([])
    if seed:
        nm = run.sh(["nm", "-n", "--defined-only", exe]).stdout.split("\n")
        syms = [l.split()[2] for l in nm if len(l.split()) == 3 and l.split()[1] in ("t", "T")]
        random.Random(seed).shuffle(syms)
        order = os.path.join(kdir, f"order-{label}-p{phase}-s{seed}-{key}.txt")
        with open(order, "w") as f:
            f.write("\n".join(syms) + "\n")
        exe = build(["-C", f"link-arg=-Wl,-order_file,{order}"])
    shutil.copy2(exe, final)
    return final


def bench_epoch(exe, filt, benchtime):
    r = subprocess.run([exe] + ([] if filt == "all" else [filt]) + ["-benchtime", benchtime, "-count", "1", "-cpu", "1"],
                       capture_output=True, text=True, cwd=ROOT)
    res = {}
    for line in r.stdout.splitlines():
        f = line.split()
        if len(f) >= 4 and f[0].startswith("Benchmark") and f[3] == "ns/op":
            res[f[0][len("Benchmark"):].rsplit("-", 1)[0].lower()] = float(f[2])
    return res


def counters(exe, kernel, n):
    """(instructions, cycles) of one process running `kernel` n times."""
    p = subprocess.run(["/usr/bin/time", "-l", exe, "=" + kernel, "-benchtime", f"{n}x", "-count", "1", "-cpu", "1"],
                       capture_output=True, text=True, cwd=ROOT)
    ins = re.search(r"^\s*(\d+)\s+instructions retired", p.stderr, re.M)
    cyc = re.search(r"^\s*(\d+)\s+cycles elapsed", p.stderr, re.M)
    return (int(ins.group(1)) if ins else 0), (int(cyc.group(1)) if cyc else 0)


def per_op(exes, cells, kernel, n, tries):
    """{cell: (instructions, cycles) per op} at a fixed iteration count:
    (X(2N) - X(N)) / N, the smallest of `tries` runs of each (setup and a
    loaded machine only ever add). The cells run interleaved, order
    flipped every round, so a load drift hits every side alike. Counters,
    not wall time: retired instructions do not move with the machine's
    load; cycles move much less than wall time, but still do."""
    a, b = collections.defaultdict(list), collections.defaultdict(list)
    for r in range(tries):
        for c in (cells if r % 2 == 0 else cells[::-1]):
            a[c].append(counters(exes[c], kernel, n))
            b[c].append(counters(exes[c], kernel, 2 * n))
    return {c: ((min(x[0] for x in b[c]) - min(x[0] for x in a[c])) / n,
                (min(x[1] for x in b[c]) - min(x[1] for x in a[c])) / n) for c in cells}


STAT = {"min": min, "median": statistics.median}


def kernel_names(exe, filt):
    """Kernel names (lower case) and a rough ns/op from one short epoch each."""
    return bench_epoch(exe, filt, "50ms")


def kernels(a):
    phases = PHASES[:a.copies]
    labels = ["base"] + [c.split(":", 1)[0] for c in a.cand]
    envs = {"base": env_of(a.base)}
    for c in a.cand:
        n, _, kv = c.partition(":")
        envs[n] = dict(envs["base"], **env_of(kv))
    exes = {}
    for lab in labels:
        for i, p in enumerate(phases):
            t0 = time.time()
            exes[(lab, i)] = kernel_bin(lab, envs[lab], p, i)
            log(f"  kernels {lab} p{p} s{i}: {time.time() - t0:.0f}s")
    cells = list(exes)
    rough = kernel_names(exes[("base", 0)], a.filter)
    wall = collections.defaultdict(lambda: collections.defaultdict(list))
    if a.wall:
        for r in range(a.rounds):
            for cell in (cells if r % 2 == 0 else cells[::-1]):
                for k, ns in bench_epoch(exes[cell], a.filter, a.benchtime).items():
                    wall[cell][k].append(ns)
    out = {}
    for k in sorted(rough):
        # N ~ 0.1 s of work per run at the rough speed, at least 2 (a
        # process's setup moves ~1M instructions: noise at N = 1).
        n = max(2, int(0.1e9 / max(rough[k], 1.0)))
        po = per_op(exes, cells, k, n, a.tries)
        bi = [po[("base", i)][0] for i in range(len(phases))]
        bc = [po[("base", i)][1] for i in range(len(phases))]
        print(f"\n{k}: per op (N={n}): instructions {bi[0]:.0f}, base range {rng(bi, statistics.median(bi))};"
              f"  cycles {bc[0]:.0f}, base range {rng(bc, statistics.median(bc))}", flush=True)
        out[k] = {"base": {"ipo": bi, "cpo": bc}}
        if a.wall:
            bt = [STAT[a.stat](wall[("base", i)][k]) for i in range(len(phases))]
            print(f"  wall ns/op base range {rng(bt, statistics.median(bt))}")
            out[k]["base"]["ns"] = bt
        for lab in labels[1:]:
            ci = [po[(lab, i)][0] for i in range(len(phases))]
            cc = [po[(lab, i)][1] for i in range(len(phases))]
            _, _, vi = verdict(bi, ci)
            bm, cm, vc = verdict(bc, cc)
            im = statistics.median(ci) / statistics.median(bi) - 1
            ps_i = paired_stats(bi, ci)
            ps_c = paired_stats(bc, cc)
            print(f"  {lab:<10} instructions/op median {100 * im:+.3f}% (copy 0 {100 * (ci[0] / bi[0] - 1):+.3f}%) -> {vi};"
                  f"  cycles/op median {100 * (cm / bm - 1):+.2f}% (own range {rng(cc, cm)}) -> {vc}", flush=True)
            if ps_i or ps_c:
                print(f"  {'':<10} insns {fmt_paired(ps_i)};  cycles {fmt_paired(ps_c)}", flush=True)
            out[k][lab] = {"ipo": ci, "cpo": cc, "verdict_ipo": vi, "verdict_cpo": vc,
                           "paired_ipo": ps_i, "paired_cpo": ps_c}
            if a.wall:
                ct = [STAT[a.stat](wall[(lab, i)][k]) for i in range(len(phases))]
                _, _, vt = verdict(bt, ct)
                print(f"  {'':<10} wall ns/op median {100 * (statistics.median(ct) / statistics.median(bt) - 1):+.2f}% -> {vt}")
                out[k][lab]["ns"] = ct
    os.makedirs(OUT, exist_ok=True)
    json.dump(out, open(os.path.join(OUT, f"kernels.{'-'.join(labels)}.json"), "w"), indent=1)


def main():
    global DYLIB
    ap = argparse.ArgumentParser(usage=__doc__.replace("%", "%%"))
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("heldout", "kernels"):
        p = sub.add_parser(name)
        p.add_argument("progs" if name == "heldout" else "filter")
        p.add_argument("--cand", action="append", default=[], help="NAME:K=V,.. (repeatable)")
        p.add_argument("--base", default="", help="K=V,.. for every side")
        p.add_argument("--copies", type=int, default=4)
        p.add_argument("--phases", default="",
                       help="comma list of PLIRON_PLACE_PHASE values, one per copy (overrides --copies). "
                            "`0,0,0,0`: four random function orders of the real layout, for a candidate "
                            "that changes function alignment, which a phase pad would mask")
        p.add_argument("--rounds", type=int, default=7 if name == "heldout" else 9)
        p.add_argument("--stat", choices=["min", "median"], default="median" if name == "heldout" else "min",
                       help="per-copy statistic over rounds (min resists a loaded machine)")
        p.add_argument("--backend", default=DYLIB)
        if name == "heldout":
            p.add_argument("--no-exact", dest="exact", action="store_false")
            p.add_argument("--no-cycles", dest="cycles", action="store_false")
            p.add_argument("--keep", action="store_true")
            p.add_argument("--clean", action="store_true")
            p.add_argument("--top", type=int, default=8)
        else:
            p.add_argument("--benchtime", default="500ms", help="with --wall")
            p.add_argument("--wall", action="store_true", help="also time -benchtime epochs (load-sensitive)")
            p.add_argument("--tries", type=int, default=3, help="runs per count, the smallest kept")
    a = ap.parse_args()
    DYLIB = os.path.abspath(a.backend)
    if a.phases:
        PHASES[:] = [int(x) for x in a.phases.split(",")]
        a.copies = len(PHASES)
    a.copies = max(1, min(len(PHASES), a.copies))
    # Timings are only as good as the machine is quiet: say how busy it is.
    print(f"load average {' '.join(f'{x:.1f}' for x in os.getloadavg())} on {os.cpu_count()} cpus", flush=True)
    {"heldout": heldout, "kernels": kernels}[a.cmd](a)


if __name__ == "__main__":
    main()
