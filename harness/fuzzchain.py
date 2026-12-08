#!/usr/bin/env python3
"""Persistent overnight fuzz chains.

A chain advances a per-label seed state file, runs one bounded batch at a time,
and stops on the first nonzero runner status so the failing artifacts stay put.
Standard output is intended to be redirected to target/fuzzchain/<label>.log;
the process itself survives shell/turn boundaries when started with nohup.
"""
import argparse
import contextlib
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import memguard

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "fuzzchain")
LIB = "librustc_codegen_pliron.dll" if os.name == "nt" else (
    "librustc_codegen_pliron.dylib" if sys.platform == "darwin" else "librustc_codegen_pliron.so")
RESTART_UPDATE = 75


def head_rev():
    r = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else ""


@contextlib.contextmanager
def batch_lock(exclusive=False):
    """Serialize checkout updates against rustlantis/wasm batches.

    Batches share the lock; the updater takes it exclusively while it advances
    the checkout and rebuilds. A turnstile lock makes that writer visible to
    new readers while it waits: Linux flock does not order blocked shared and
    exclusive waiters, and otherwise continuously overlapping batches can keep
    the updater queued forever. The lock is advisory inside this lane, but
    every long-running chain and the updater use it, so an update never
    replaces the repo or target/debug underneath a live batch."""
    if os.name == "nt":
        yield
        return
    import fcntl
    os.makedirs(OUT, exist_ok=True)
    with open(os.path.join(OUT, "batch.lock"), "a") as f, \
            open(os.path.join(OUT, "batch-turnstile.lock"), "a") as turnstile:
        fcntl.flock(turnstile, fcntl.LOCK_EX)
        try:
            fcntl.flock(f, fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
        finally:
            fcntl.flock(turnstile, fcntl.LOCK_UN)
        try:
            yield
        finally:
            fcntl.flock(f, fcntl.LOCK_UN)


def updated_since(start_rev):
    return start_rev and head_rev() != start_rev


def restart_if_updated(a, st, start_rev):
    if not updated_since(start_rev):
        return False
    st["status"] = "restart-update"
    save_state(a.label, st)
    print(f"{a.label}: checkout updated; restarting with the new harness", flush=True)
    return True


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


def wait_resources(a):
    quiet = 0
    while True:
        action, why = memguard.check(ROOT, max_load=a.max_load, min_memfree=a.min_memfree, min_swapfree=a.min_swapfree)
        if action == "ok":
            print(f"[{time.strftime('%H:%M:%S')}] resources: {why}", flush=True)
            return True
        if action == "stop":
            print(f"[{time.strftime('%H:%M:%S')}] STOP: {why}", flush=True)
            return False
        # Stand down rather than compete with memory pressure: log the first
        # transition and then roughly once per hour while paused.
        if quiet % 60 == 0:
            print(f"[{time.strftime('%H:%M:%S')}] waiting: {why}", flush=True)
        quiet += 1
        time.sleep(60)


def run_guarded(cmd, a, label, env):
    """Run one batch, SIGSTOPing its process group while the machine is under
    memory/load pressure and resuming it when the guard clears. The chain thus
    stands down instead of asking earlyoom to choose a victim."""
    p = subprocess.Popen(cmd, cwd=ROOT, env=env, start_new_session=True)
    stopped = False
    while True:
        try:
            return p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        action, why = memguard.check(ROOT, max_load=a.max_load, min_memfree=a.min_memfree, min_swapfree=a.min_swapfree)
        try:
            # Load throttles only at batch boundaries. SIGSTOPping for load
            # alone freezes the child while its inner subprocess timeouts keep
            # running, manufacturing false generate and compile timeouts.
            # Memory/swap pressure is the case where stopping is better than
            # letting earlyoom choose a victim.
            if action == "wait" and not stopped and ("memory" in why or "swap" in why):
                os.killpg(p.pid, signal.SIGSTOP)
                stopped = True
                print(f"[{time.strftime('%H:%M:%S')}] {label}: paused child ({why})", flush=True)
            elif action == "ok" and stopped:
                os.killpg(p.pid, signal.SIGCONT)
                stopped = False
                print(f"[{time.strftime('%H:%M:%S')}] {label}: resumed child ({why})", flush=True)
        except ProcessLookupError:
            pass


def copy_results(label, start, end):
    src = os.path.join(ROOT, "target", "harness", "fuzz", f"results-{label}.json")
    if os.path.exists(src):
        d = os.path.join(OUT, "results")
        os.makedirs(d, exist_ok=True)
        shutil.copy2(src, os.path.join(d, f"{label}-{start}-{end}.json"))


def rustlantis(a):
    st = load_state(a.label, a.start)
    start_rev = head_rev()
    if st.get("status") == "failed":
        print(f"{a.label}: already failed at seed {st.get('failed_seed')}; not restarting", flush=True)
        return 1
    for _ in range(a.rounds):
        if not wait_resources(a):
            st["status"] = "stopped-resource"
            save_state(a.label, st)
            return 2
        if restart_if_updated(a, st, start_rev):
            return RESTART_UPDATE
        with batch_lock():
            if restart_if_updated(a, st, start_rev):
                return RESTART_UPDATE
            snapshot_backend(False)
            start, end = st["next"], st["next"] + a.window
            env = dict(os.environ, PLIRON_PROFILE="fuzzchain-backend", PLIRON_FUZZ_JOBS=str(a.jobs),
                       PLIRON_FUZZ_RESULTS=f"results-{a.label}.json", **a.env)
            cmd = [sys.executable, "-I", "harness/run.py", "--suite", "fuzz", "--no-build", "--fail-fast",
                   "--fuzz-seeds", f"{start}:{end}"]
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: seeds [{start}..{end}) jobs={a.jobs}", flush=True)
            t = time.time()
            rc = run_guarded(cmd, a, a.label, env)
            copy_results(a.label, start, end)
        st["rounds"] = st.get("rounds", 0) + 1
        if rc:
            st.update(status="failed", failed_seed=start, failed_range=[start, end], rc=rc)
            save_state(a.label, st)
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: FAIL rc={rc} range [{start}..{end}); stopping", flush=True)
            return rc
        st["next"] = end
        st["status"] = "running"
        save_state(a.label, st)
        print(f"[{time.strftime('%H:%M:%S')}] {a.label}: pass range [{start}..{end}) in {time.time()-t:.1f}s", flush=True)
    st["status"] = "completed-rounds"
    save_state(a.label, st)
    return 0


def wasm(a):
    st = load_state(a.label, a.start)
    start_rev = head_rev()
    if st.get("status") == "failed":
        print(f"{a.label}: already failed at seed {st.get('failed_seed')}; not restarting", flush=True)
        return 1
    for _ in range(a.rounds):
        if not wait_resources(a):
            st["status"] = "stopped-resource"
            save_state(a.label, st)
            return 2
        if restart_if_updated(a, st, start_rev):
            return RESTART_UPDATE
        with batch_lock():
            if restart_if_updated(a, st, start_rev):
                return RESTART_UPDATE
            backend = snapshot_backend(True)
            seed = st["next"]
            env = dict(os.environ, BACKEND=backend, KEEP_STOCK="1", KEEP_PLIRON="1", **a.env)
            cmd = ["bash", "tests/wasm/fuzz.sh", str(seed), str(a.batch)]
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: wasm seed {seed} batch={a.batch}", flush=True)
            t = time.time()
            rc = run_guarded(cmd, a, a.label, env)
        if rc:
            faildir = os.path.join(OUT, "failures", f"wasm-{seed}")
            os.makedirs(faildir, exist_ok=True)
            artifacts = [("target/wasm-fuzz/crate/lib.rs", "lib.rs"),
                         ("target/wasm-fuzz/p/wasm32-unknown-unknown/release/wasmfuzz.wasm", "pliron.wasm"),
                         ("target/wasm-fuzz/s/wasm32-unknown-unknown/release/wasmfuzz.wasm", "stock.wasm")]
            for rel, outname in artifacts:
                src = os.path.join(ROOT, rel)
                if os.path.exists(src):
                    shutil.copy2(src, os.path.join(faildir, outname))
            st.update(status="failed", failed_seed=seed, rc=rc)
            save_state(a.label, st)
            print(f"[{time.strftime('%H:%M:%S')}] {a.label}: FAIL rc={rc} seed {seed}; artifacts in {faildir}", flush=True)
            return rc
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
        p.add_argument("--max-load", type=float, default=36.0)
        p.add_argument("--min-memfree", type=int, default=0, help="stand down below this memory-free percent")
        p.add_argument("--min-swapfree", type=int, default=0, help="stand down below this swap-free percent")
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
