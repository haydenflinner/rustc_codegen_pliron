#!/usr/bin/env python3
"""Persistent overnight fuzz chains.

A chain advances a per-label seed state file, runs one bounded batch at a time,
and stops on the first nonzero runner status so the failing artifacts stay put.
Standard output is intended to be redirected to target/fuzzchain/<label>.log;
the process itself survives shell/turn boundaries when started with nohup.
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "fuzzchain")
LIB = "librustc_codegen_pliron.dll" if os.name == "nt" else (
    "librustc_codegen_pliron.dylib" if sys.platform == "darwin" else "librustc_codegen_pliron.so")


def state_path(label):
    return os.path.join(OUT, f"state-{label}.json")


def load_state(label, start):
    try:
        st = json.load(open(state_path(label)))
        st.setdefault("next", start)
        return st
    except (OSError, ValueError):
        return {"next": start, "status": "running", "rounds": 0}


def save_state(label, st):
    os.makedirs(OUT, exist_ok=True)
    tmp = state_path(label) + ".tmp"
    json.dump(st, open(tmp, "w"), indent=1)
    os.replace(tmp, state_path(label))


def sha_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()[:16]


def snapshot_backend(keyed=False):
    """Copy the current shared debug dylib. A copy insulates a batch from a
    concurrent rebuild; keyed copies additionally make wasm cargo rebuild when
    backend contents change because its -Zcodegen-backend path changes."""
    src = os.path.join(ROOT, "target", "debug", LIB)
    if keyed:
        d = os.path.join(OUT, "backends", sha_file(src))
    else:
        d = os.path.join(ROOT, "target", "fuzzchain-backend")
    dst = os.path.join(d, LIB)
    os.makedirs(d, exist_ok=True)
    if not os.path.exists(dst) or sha_file(dst) != sha_file(src):
        tmp = dst + f".{os.getpid()}"
        shutil.copy2(src, tmp)
        os.replace(tmp, dst)
    return dst


def resources():
    """(ok, why): leave enough disk for other lanes and don't add rustc load to
    an already saturated machine."""
    free = shutil.disk_usage(ROOT).free / (1 << 30)
    try:
        import re
        nums = re.findall(r"[0-9]+(?:\\.[0-9]+)?", subprocess.check_output(["sysctl", "-n", "vm.loadavg"], text=True))
        load = float(nums[0]) if nums else 0.0
    except Exception:
        load = 0.0
    if free < 10:
        return False, f"disk free {free:.1f}GiB below 10GiB floor"
    if load > 36:
        return False, f"load1 {load:.1f} above 36"
    return True, f"disk {free:.1f}GiB load1 {load:.1f}"


def wait_resources():
    while True:
        ok, why = resources()
        if ok:
            print(f"[{time.strftime('%H:%M:%S')}] resources: {why}", flush=True)
            return True
        if why.startswith("disk"):
            print(f"[{time.strftime('%H:%M:%S')}] STOP: {why}", flush=True)
            return False
        print(f"[{time.strftime('%H:%M:%S')}] waiting: {why}", flush=True)
        time.sleep(60)


def copy_results(label, start, end):
    src = os.path.join(ROOT, "target", "harness", "fuzz", f"results-{label}.json")
    if os.path.exists(src):
        d = os.path.join(OUT, "results")
        os.makedirs(d, exist_ok=True)
        shutil.copy2(src, os.path.join(d, f"{label}-{start}-{end}.json"))


def rustlantis(a):
    st = load_state(a.label, a.start)
    if st.get("status") == "failed":
        print(f"{a.label}: already failed at seed {st.get('failed_seed')}; not restarting", flush=True)
        return 1
    for _ in range(a.rounds):
        if not wait_resources():
            st["status"] = "stopped-resource"
            save_state(a.label, st)
            return 2
        snapshot_backend(False)
        start, end = st["next"], st["next"] + a.window
        env = dict(os.environ, PLIRON_PROFILE="fuzzchain-backend", PLIRON_FUZZ_JOBS=str(a.jobs),
                   PLIRON_FUZZ_RESULTS=f"results-{a.label}.json", **a.env)
        cmd = [sys.executable, "-I", "harness/run.py", "--suite", "fuzz", "--no-build", "--fail-fast",
               "--fuzz-seeds", f"{start}:{end}"]
        print(f"[{time.strftime('%H:%M:%S')}] {a.label}: seeds [{start}..{end}) jobs={a.jobs}", flush=True)
        t = time.time()
        r = subprocess.run(cmd, cwd=ROOT, env=env)
        copy_results(a.label, start, end)
        st["rounds"] = st.get("rounds", 0) + 1
        if r.returncode:
            st.update(status="failed", failed_seed=start, failed_range=[start, end], rc=r.returncode)
            save_state(a.label, st)
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: FAIL rc={r.returncode} range [{start}..{end}); stopping", flush=True)
            return r.returncode
        st["next"] = end
        st["status"] = "running"
        save_state(a.label, st)
        print(f"[{time.strftime('%H:%M:%S')}] {a.label}: pass range [{start}..{end}) in {time.time()-t:.1f}s", flush=True)
    st["status"] = "completed-rounds"
    save_state(a.label, st)
    return 0


def wasm(a):
    st = load_state(a.label, a.start)
    if st.get("status") == "failed":
        print(f"{a.label}: already failed at seed {st.get('failed_seed')}; not restarting", flush=True)
        return 1
    for _ in range(a.rounds):
        if not wait_resources():
            st["status"] = "stopped-resource"
            save_state(a.label, st)
            return 2
        backend = snapshot_backend(True)
        seed = st["next"]
        env = dict(os.environ, BACKEND=backend, KEEP_STOCK="1", KEEP_PLIRON="1", **a.env)
        cmd = ["bash", "tests/wasm/fuzz.sh", str(seed), str(a.batch)]
        print(f"[{time.strftime('%H:%M:%S')}] {a.label}: wasm seed {seed} batch={a.batch}", flush=True)
        t = time.time()
        r = subprocess.run(cmd, cwd=ROOT, env=env)
        if r.returncode:
            faildir = os.path.join(OUT, "failures", f"wasm-{seed}")
            os.makedirs(faildir, exist_ok=True)
            artifacts = [("target/wasm-fuzz/crate/lib.rs", "lib.rs"),
                         ("target/wasm-fuzz/p/wasm32-unknown-unknown/release/wasmfuzz.wasm", "pliron.wasm"),
                         ("target/wasm-fuzz/s/wasm32-unknown-unknown/release/wasmfuzz.wasm", "stock.wasm")]
            for rel, outname in artifacts:
                src = os.path.join(ROOT, rel)
                if os.path.exists(src):
                    shutil.copy2(src, os.path.join(faildir, outname))
            st.update(status="failed", failed_seed=seed, rc=r.returncode)
            save_state(a.label, st)
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: FAIL rc={r.returncode} seed {seed}; artifacts in {faildir}", flush=True)
            return r.returncode
        st["next"] = seed + 1
        st["rounds"] = st.get("rounds", 0) + 1
        st["status"] = "running"
        save_state(a.label, st)
        print(f"[{time.strftime('%H:%M:%S')}] {a.label}: pass wasm seed {seed} in {time.time()-t:.1f}s", flush=True)
    st["status"] = "completed-rounds"
    save_state(a.label, st)
    return 0


def parse_env(items):
    out = {}
    for x in items or []:
        k, v = x.split("=", 1)
        out[k] = v
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="mode", required=True)
    for name in ("rustlantis", "wasm"):
        p = sub.add_parser(name)
        p.add_argument("--label", required=True)
        p.add_argument("--start", type=int, required=True)
        p.add_argument("--rounds", type=int, default=1000000)
        p.add_argument("--env", action="append", default=[], help="extra K=V for the runner")
        if name == "rustlantis":
            p.add_argument("--window", type=int, default=100)
            p.add_argument("--jobs", type=int, default=3)
        else:
            p.add_argument("--batch", type=int, default=20)
    a = ap.parse_args()
    a.env = parse_env(a.env)
    os.makedirs(OUT, exist_ok=True)
    return rustlantis(a) if a.mode == "rustlantis" else wasm(a)


if __name__ == "__main__":
    sys.exit(main())
