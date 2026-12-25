#!/usr/bin/env -S python3 -I
# r[verify clif.check]
# r[verify verify.gate.green]
# r[verify verify.gate.legs]
# r[verify verify.gate.stanzas]
# r[verify verify.gate.vacuous]
# r[verify verify.gate.hosts]
# r[verify verify.poison]
# r[verify verify.corpus.replay]
# r[verify verify.corpus.known]
# r[verify verify.fuzz.regress]
"""Merge gate: everything a change must pass before it lands, in parallel.

Usage: harness/gate.py [--jobs N] [--skip unit,wasm,...] [--only a,b]
                       [--full] [--record]
       harness/gate.py --install-hook      run the gate from git's pre-push hook

Runs, after one `cargo build`:
  unit      cargo test for the stable crates (pliron-cfg, -clif-opt, -ir-opt)
  unit:waffle  cargo test for vendor/waffle (its own workspace, --locked)
  <stanza>  every `./test.sh` stanza (nostd, std, licm, ...) as its own
            job — TEST_NOBUILD=1 ./test.sh --only=<stanza>
  corpus:*  `clif-check report --check` over each recorded corpus under
            target/corpus/ (harness/corpus.sh), with the verifier after
            every step (PLIRON_VERIFY=full); fails on any verifier error,
            panic, or interpreter mismatch not listed in
            harness/expectations/corpus-known.txt. A corpus over
            CORPUS_SAMPLE_OVER functions (`harness/corpus.sh clcg`:
            cranelift-codegen, ~38k) is sampled, every Nth function, to
            about that many; `--full` replays all of it (~1 min more).
  slrank    `clif-check slrank` over every 4th std corpus function (`--full`:
            all): the pipeline commutes with relabelling source locations,
            value labels and variable slot keys, which the rank-keyed pipe
            cache (PLIRON_PIPECACHE_SLRANK, PLIRON_PIPECACHE_LABRANK) needs
  rafuzz    harness/rafuzz.py quick (~15 s): fixed regalloc2 fuzz seeds under
            four knob combinations and the smoke corpus with regalloc2's
            checker; only when vendor/regalloc2, cranelift's machinst or the
            fuzzer changed since main (docs/regalloc.md)
The `wasm` stanza (tests/wasm/run.sh) is OFF by default: it rebuilds core/std
through the backend for every backend change (~4 min). The default gate runs
`wasm_smoke` — emit->link->run, ~1 s — instead. `--full` or `--only wasm`
adds the sysroot legs; run it before landing wasm/wpeep/linker changes.
--record (re)records the smoke and std corpora first (~40 s).

Logs: target/gate/<job>.log; summary: target/gate/summary.json (read by the
live dashboard). Exit status is nonzero when any job fails. Bypass the hook
with `git push --no-verify` — and say so in the commit/ledger.
"""
import argparse, concurrent.futures as cf, json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target/gate")
# r[impl verify.corpus.known]
KNOWN = os.path.join(ROOT, "harness/expectations/corpus-known.txt")
WIN = os.name == "nt"
# PLIRON_PROFILE=<cargo profile> (default debug) gates that profile's build,
# e.g. `fast` (docs/dev-loop.md); test.sh and run.py read the same variable.
PROFILE = os.environ.get("PLIRON_PROFILE", "debug")
PROFILE_ARGS = [] if PROFILE == "debug" else ["--profile", PROFILE]
CLIF_CHECK = os.path.join(ROOT, "target", PROFILE, "clif-check.exe" if WIN else "clif-check")
# Bash for .sh legs: CreateProcess doesn't honor `#!/bin/sh`, so the
# shell scripts need an explicit interpreter on Windows. Prefer Git Bash
# over the WSL System32\bash.exe stub (matching parity.py and ctime.py).
def _git_bash():
    if not WIN:
        return shutil.which("bash") or shutil.which("sh")
    for c in (
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        shutil.which("bash"),
        shutil.which("sh"),
    ):
        if c and os.path.isfile(c) and "system32" not in c.lower() and "windowsapps" not in c.lower():
            return c
    return shutil.which("bash") or shutil.which("sh")


BASH = _git_bash()


# test.sh stanzas the gate also runs under PLIRON_SM_POISON (`poison:*`).
# `o0std` is the only one at opt-level 0, where std's bodies arrive as
# optimized MIR with storage markers and no IR pass reshapes them.
POISON_STANZAS = ["std", "unwind", "unwindstd", "loopvec", "pgo", "mirshapes", "inlinecm", "unroll", "sroa", "licm", "o0std"]

# rustlantis seeds that exposed real bugs: slp same-address splat
# (538, 683, 730), loadfwd's dead-pair poisoning (810, 1276) and loop
# analysis hanging on unreachable preds (1776, compile timeout), and
# offset+width overflow in loadfwd/dse range math (2542), slp treating an
# escaped slot as disjoint from untracked pointers (3938) and cparm chasing a
# replacement cycle forever (2187, compile timeout), 2026-10-22; slp offset
# adds and loopvec's coefficient negation overflowing at the i64 edge
# (5042, 5542, 4895), and slp moving a store past a narrow `uload32` of its
# bytes (4940), 2026-10-24; slotmerge's starts-mode coalescing ignoring an
# earlier pair's copy window (13475, -O0), 2026-10-27; loadfwd keeping a
# loc named by an operand-frozen stop across a store through the plain name
# (16782, hang) and sroa leaving a flow-reached by-value call arg unpinned
# (16787, segfault), 2026-10-31; clifpeep's `ceval` keeping an `ireduce`'s
# high bits (24242), slotprom skipping the writeback before an sret call
# whose return value covers only part of the slot (26212, 26694), and load
# PRE's iso-aware "clobbered earlier in this block" check (27992), and
# celim's signed nowrap test for a downward offset (27004), and webmerge
# closing a cycle in its param map (30177, compile hang), and slotmerge's
# `slot_at` overflowing on a wrapped offset (31625, ICE), 2026-11-01;
# memcpyopt missing accesses through an escaped destination pointer
# (30621, 30696, 31403) and aarch64 `ubfiz`/`bfi` fusion placing i8/i16
# fields at bit 16+k (30694, 31084), 2026-11-12.
# Stanzas re-run with a default-off pass enabled (`optin:<stanza>` jobs).
OPTIN_STANZAS = {"bytescan": {"PLIRON_BYTESCAN": "1"},
                 "noret": {"PLIRON_NORETUDF": "1"},
                 "unwind": {"PLIRON_NORETUDF": "1"},
                 "unwindstd": {"PLIRON_NORETUDF": "1"},
                 "cmp3": {"PLIRON_EDGEHOIST": "1", "PLIRON_FLAGX": "1"},
                 "elabloops": {"PLIRON_EDGEHOIST": "1", "PLIRON_FLAGX": "1"},
                 "selmul": {"PLIRON_EDGEHOIST": "1", "PLIRON_FLAGX": "1"},
                 "inlinecm": {"PLIRON_INLINE_WARMCALLS": "0"},
                 "unroll": {"PLIRON_FCMPFOLD": "1", "PLIRON_FMUL1": "1", "PLIRON_UNROLL2": "1"},
                 "sretnosync": {"PLIRON_SROA_SRETNOSYNC": "1"},
                 "sroa": {"PLIRON_SROA_PERSLICE": "1"},
                 "mirshapes": {"PLIRON_LDNARROW": "1"},
                 "shrinkwrap": {"PLIRON_SHRINKWRAP": "1"},
                 "std": {"PLIRON_SLOTCONST": "1", "PLIRON_UNDEFPHI": "1"},
                 "wasm_smoke": {"PLIRON_WASM_CONSTLOCAL": "1", "PLIRON_WASM_BLKHOIST": "1"},
                 # Emulated-EH fallback on Windows (native SEH is default-on):
                 # keep `PLIRON_SEH=0` exercised alongside default SEH.
                 "rusttailcc": {"PLIRON_SEH": "0"},
                 # Cranelift Fastalloc fallback at -O0 (TPDE is default-on on x86-64 ELF):
                 # keep `PLIRON_TPDE=0` exercised alongside default TPDE.
                 "o0std": {"PLIRON_TPDE": "0"}}
FUZZ_REGRESS = [538, 683, 730, 810, 1276, 1776, 1939, 2187, 2542, 2598, 3441, 3938, 4895, 4940, 5042, 5542, 8631, 12309, 21920,
                13475, 16782, 16787, 16980, 17028, 18889, 20430, 24242, 26212, 26694, 27004, 27992, 30177,
                31625, 22177, 30621, 30694, 30696, 31084, 31403, 202817, 308218]


def shell(cmd):
    """Prefix `bash`/`sh` for `.sh` commands on Windows (no shebang exec)."""
    if WIN and cmd and cmd[0].endswith(".sh"):
        return [(BASH or "bash")] + [cmd[0].replace("./", "", 1) if cmd[0].startswith("./") else cmd[0]] + cmd[1:]
    return cmd


# r[impl verify.gate.stanzas]
def stanzas():
    src = open(os.path.join(ROOT, "test.sh")).read()
    names = re.findall(r"want ([\w-]+) && t_\w+", src)  # stanza names may hold `-`
    return [n for n in names if n not in ("sysroot", "mold")]


def run(name, cmd, env=None, timeout=1800):
    log = os.path.join(OUT, name.replace(":", "_") + ".log")
    t = time.time()
    with open(log, "w") as f:
        try:
            r = subprocess.run(cmd, cwd=ROOT, stdout=f, stderr=subprocess.STDOUT, timeout=timeout,
                               env=dict(os.environ, **(env or {})))
            rc = r.returncode
        except subprocess.TimeoutExpired:
            rc = "timeout"
    return {"job": name, "ok": rc == 0, "rc": rc, "secs": round(time.time() - t, 1), "log": log}


# A corpus with more functions than this is replayed as a sample of about
# this many (every Nth file of the sorted list; `--full` replays it all).
CORPUS_SAMPLE_OVER = 5000


def corpus_job(dirname, full=False):
    name = f"corpus:{dirname}"
    out = os.path.join(OUT, f"corpus_{dirname}.json")
    src = os.path.join(ROOT, "target/corpus", dirname)
    n = sum(f.endswith(".clif") for _, _, fs in os.walk(src) for f in fs)
    every = 1 if full else max(1, round(n / CORPUS_SAMPLE_OVER))
    # The verifier after every step: a step that leaves invalid IR which a
    # later step happens to clean up is otherwise invisible to a replay
    # (webmerge on a dead self-loop, found compiling cranelift-codegen).
    env = {"PLIRON_VERIFY": "full"}
    # A corpus recorded from a wasm32 build (`PLIRON_CORPUS=<dir>` on
    # harness/v8/variant.sh or the dsa repo's pliron-bench/build.sh) has i32 pointers and
    # went through the wasm step list: name its directory `wasm-*` and it
    # is replayed that way. Replayed as native code every function panics.
    if dirname.startswith("wasm"):
        env["PLIRON_CLIF_WASM"] = "1"
    res = run(name, [CLIF_CHECK, "report", src, out, "--check", "--every", str(every)], env)
    known = set()
    if os.path.exists(KNOWN):
        known = {l.split("#")[0].strip() for l in open(KNOWN)} - {""}
    try:
        rep = json.load(open(out))
    except (OSError, ValueError):
        res["ok"] = False
        return res
    bad = [f for f in rep["functions"] if f["status"] in ("mismatch", "verifier", "panic")]
    new = [f for f in bad if f"{dirname}/{f['file']}" not in known]
    res.update(ok=not new, counts=rep["counts"], new_failures=[f"{f['status']}: {f['file']}" for f in new][:50])
    return res


# r[impl verify.gate.green]
def install_hook():
    hooks = subprocess.check_output(["git", "rev-parse", "--git-common-dir"], cwd=ROOT, text=True).strip()
    path = os.path.join(ROOT, hooks, "hooks", "pre-push")
    with open(path, "w") as f:
        f.write("#!/bin/sh\n# Installed by harness/gate.py --install-hook. Bypass: git push --no-verify\n"
                "exec python harness/gate.py\n")
    os.chmod(path, 0o755)
    print(f"gate: installed {path}")


# r[impl verify.gate.legs]
# r[impl verify.gate.hosts]
def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("--jobs", type=int, default=max(2, (os.cpu_count() or 4) // 2))
    ap.add_argument("--skip", default="")
    ap.add_argument("--only", default="")
    ap.add_argument("--full", action="store_true",
                    help="include heavyweight legs off by default (wasm sysroot builds, whole big corpora)")
    ap.add_argument("--record", action="store_true")
    ap.add_argument("--install-hook", action="store_true")
    a = ap.parse_args()
    if a.install_hook:
        return install_hook()
    os.makedirs(OUT, exist_ok=True)
    for f in os.listdir(OUT):
        os.remove(os.path.join(OUT, f))
    os.environ.setdefault("RUSTC_ICE", os.path.join(ROOT, "target/ices"))
    t0 = time.time()
    rev = subprocess.run(["git", "describe", "--always", "--dirty"], cwd=ROOT, capture_output=True,
                         text=True).stdout.strip()
    summary = {"rev": rev, "started": int(t0), "jobs": [], "state": "running"}

    def save():
        tmp = os.path.join(OUT, "summary.json.tmp")
        json.dump(summary, open(tmp, "w"), indent=1)
        os.replace(tmp, os.path.join(OUT, "summary.json"))

    save()
    build = run("build", ["cargo", "build", *PROFILE_ARGS, "-p", "rustc_codegen_pliron", "-p", "pliron-clif-check"])
    summary["jobs"].append(build)
    if not build["ok"]:
        summary["state"] = "failed"
        save()
        print(open(build["log"]).read()[-3000:])
        sys.exit("gate: build failed")
    if a.record:
        for s in ("smoke", "std"):
            summary["jobs"].append(run(f"record:{s}", shell(["harness/corpus.sh", s])))
    skip = set(filter(None, a.skip.split(",")))
    only = set(filter(None, a.only.split(",")))
    want = lambda n: (not only or n in only or n.split(":")[0] in only) and n not in skip and n.split(":")[0] not in skip
    jobs = []
    if want("unit"):
        jobs.append(("unit", lambda: run("unit", ["cargo", "test", "-q", *PROFILE_ARGS, "-p", "pliron-cfg", "-p",
                                                  "pliron-clif-opt", "-p", "pliron-ir-opt", "-p",
                                                  "pliron-clif-check"])))
    # vendor/waffle is its own workspace root (not a member of ours), with
    # a committed lockfile: its unit and integration tests run in place.
    if want("unit:waffle"):
        jobs.append(("unit:waffle", lambda: run("unit:waffle", ["cargo", "test", "-q", "--locked",
                                                                "--manifest-path", "vendor/waffle/Cargo.toml",
                                                                "--target-dir", "target/waffle-test"])))
    # Slowest first so the pool's tail is short.
    order = sorted(stanzas(), key=lambda n: n not in ("pgo", "std", "unwind"))
    for n in order:
        if want(n):
            jobs.append((n, lambda n=n: run(n, shell(["./test.sh", f"--only={n}"]), {"TEST_NOBUILD": "1"})))
    # The same stanzas under `PLIRON_SM_POISON=1`: slotmerge merges nothing
    # and overwrites every slot it would consider with 0xA5 outside its
    # computed live interval, so a wrong interval fails at the first stale
    # read even where no merge would have reused the bytes. It found four
    # real slotmerge liveness bugs (docs/history/2026-10-24-*). Slot-heavy
    # stanzas only; each in its own TEST_OUT so it can't race its plain run.
    for n in POISON_STANZAS:
        if want(f"poison:{n}") and n in order:
            jobs.append((f"poison:{n}", lambda n=n: run(f"poison:{n}", shell(["./test.sh", f"--only={n}"]),
                         {"TEST_NOBUILD": "1", "PLIRON_SM_POISON": "1",
                          "TEST_OUT": f"target/tests-poison/{n}"})))
    # Opt-in passes over the stanzas written for them, each in its own
    # TEST_OUT: a default-off pass still gets a regression run per gate.
    for n, env in OPTIN_STANZAS.items():
        if want(f"optin:{n}") and n in order:
            jobs.append((f"optin:{n}", lambda n=n, env=env: run(f"optin:{n}", shell(["./test.sh", f"--only={n}"]),
                         {"TEST_NOBUILD": "1", **env, "TEST_OUT": f"target/tests-optin/{n}"})))
    # The wasm sysroot leg is opt-in: four -Zbuild-std builds per backend
    # change makes it ~10x every other job. wasm_smoke covers emit->link->run.
    if (a.full or "wasm" in only) and "wasm" not in skip:
        jobs.append(("wasm", lambda: run("wasm", shell(["./test.sh", "--only=wasm"]),
                                         {"TEST_NOBUILD": "1"})))
    # rustlantis seeds that found miscompiles (needs the sibling rustlantis
    # generator; the job reports a skip without it).
    # r[impl verify.fuzz.regress]
    # r[impl verify.gate.vacuous]
    if want("fuzzreg"):
        seeds = ",".join(str(s) for s in FUZZ_REGRESS)
        jobs.append(("fuzzreg", lambda: run("fuzzreg", [sys.executable, "-I", "harness/run.py", "--suite", "fuzz",
                                                        "--no-build", "--fuzz-seeds", seeds])))
    # Register allocation: seconds of seeded fuzzing when it changed.
    if want("rafuzz"):
        jobs.append(("rafuzz", lambda: run("rafuzz", [sys.executable, "-I", "harness/rafuzz.py", "quick",
                                                      "--if-changed", "--clif-check", CLIF_CHECK])))
    cdir = os.path.join(ROOT, "target/corpus")
    # The rank-keyed whole-pipeline cache (`PLIRON_PIPECACHE_SLRANK`,
    # `_LABRANK`) assumes no step computes with a source location, a value
    # label or a variable slot key: the pipeline run on relabelled ids must
    # be the relabelled run. `clif-check slrank`
    # checks it on the std corpus (every 4th function, ~2 s release); a
    # step that groups or orders by a location's value fails it.
    if want("slrank") and os.path.isdir(os.path.join(cdir, "std")):
        jobs.append(("slrank", lambda: run("slrank", [CLIF_CHECK, "slrank", os.path.join(cdir, "std"),
                                                      "--every", "1" if a.full else "4"],
                                           {"PLIRON_STEPCACHE": "0", "PLIRON_MEMCACHE": "0"})))
    for d in sorted(os.listdir(cdir)) if os.path.isdir(cdir) else []:
        if want(f"corpus:{d}"):
            jobs.append((f"corpus:{d}", lambda d=d: corpus_job(d, a.full)))
    with cf.ThreadPoolExecutor(a.jobs) as ex:
        futs = {ex.submit(fn): n for n, fn in jobs}
        for fut in cf.as_completed(futs):
            r = fut.result()
            summary["jobs"].append(r)
            save()
            print(f"  {'ok  ' if r['ok'] else 'FAIL'} {r['job']:<16} {r['secs']:>6}s"
                  + ("" if r["ok"] else f"  {r['log']}"), flush=True)
            for nf in r.get("new_failures", [])[:5]:
                print(f"       {nf}")
    bad = [j for j in summary["jobs"] if not j["ok"]]
    summary.update(state="failed" if bad else "passed", secs=round(time.time() - t0, 1))
    save()
    print(f"gate: {'FAILED' if bad else 'passed'} — {len(summary['jobs'])} jobs in {summary['secs']}s ({rev})")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
