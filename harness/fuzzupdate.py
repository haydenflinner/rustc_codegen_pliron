#!/usr/bin/env python3
"""Advance a long-running fuzz checkout at safe batch boundaries.

The updater polls origin/main, waits for rustlantis/wasm fuzz batches to drain
through fuzzchain.batch_lock, fast-forwards the checkout, rebuilds the backend
and clif-check once, and records the result in target/fuzzchain/updater.json.
Chains notice the new HEAD at their next boundary and exit RESTART_UPDATE so
their service wrappers restart them with the new harness.
"""
import argparse
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fuzzchain

ROOT = fuzzchain.ROOT
OUT = fuzzchain.OUT
STATE = os.path.join(OUT, "updater.json")
BUILD_LOG = os.path.join(OUT, "updater-build.log")


def git(*args, check=False):
    r = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError((r.stderr or r.stdout)[-1000:])
    return r


def rev(ref):
    r = git("rev-parse", ref)
    return r.stdout.strip() if r.returncode == 0 else ""


def say(s):
    print(f"[{time.strftime('%H:%M:%S')}] updater: {s}", flush=True)


def save(st):
    os.makedirs(OUT, exist_ok=True)
    tmp = STATE + ".tmp"
    json.dump(st, open(tmp, "w"), indent=1)
    os.replace(tmp, STATE)


def load():
    try:
        return json.load(open(STATE))
    except (OSError, ValueError):
        return {}


def build():
    say("building rustc_codegen_pliron and clif-check")
    cmd = ["cargo", "build", "-p", "rustc_codegen_pliron", "-p", "pliron-clif-check"]
    with open(BUILD_LOG, "w") as log:
        r = subprocess.run(cmd, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
    return r.returncode


def dirty():
    return bool(git("status", "--porcelain", "--untracked-files=no").stdout.strip())


def branch_name():
    return git("symbolic-ref", "--quiet", "--short", "HEAD").stdout.strip()


def local_branch(ref):
    return ref.split("/", 1)[1] if "/" in ref else ref


def update_once(a):
    st = load()
    git("fetch", "origin")
    head, remote = rev("HEAD"), rev(a.branch)
    if not remote:
        st.update(status="error", error=f"cannot resolve {a.branch}", time=int(time.time()))
        save(st)
        say(f"cannot resolve {a.branch}")
        return 1, False
    if head == remote and branch_name() == local_branch(a.branch) and st.get("built_rev") == head:
        st.update(status="current", rev=head, remote=remote, time=int(time.time()))
        save(st)
        say(f"current at {head[:8]}")
        return 0, False
    if dirty():
        st.update(status="blocked-dirty", rev=head, remote=remote, time=int(time.time()))
        save(st)
        say("checkout has tracked modifications; not updating")
        return 1, False

    say(f"waiting for fuzz batch boundary ({head[:8]} -> {remote[:8]}, built {st.get('built_rev', 'none')[:8]})")
    with fuzzchain.batch_lock(exclusive=True):
        git("fetch", "origin")
        head, remote = rev("HEAD"), rev(a.branch)
        local = local_branch(a.branch)
        changed = head != remote or branch_name() != local
        if changed:
            say(f"fast-forwarding {head[:8]} -> {remote[:8]}")
            r = git("checkout", "--quiet", local)
            if not r.returncode:
                r = git("merge", "--ff-only", a.branch)
            if r.returncode:
                err = (r.stderr or r.stdout)[-1000:]
                st.update(status="merge-failed", rev=head, remote=remote, error=err, time=int(time.time()))
                save(st)
                say("fast-forward failed; see updater.json")
                return 1, False
            head = rev("HEAD")
        rc = build()
        st.update(rev=head, remote=remote, time=int(time.time()))
        if rc:
            st.update(status="build-failed", built_rev="")
            save(st)
            say(f"build failed at {head[:8]}; see {BUILD_LOG}")
            return 1, changed
        st.update(status="updated" if changed else "built", built_rev=head)
        save(st)
        say(f"ready at {head[:8]}")
        return 0, changed


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--branch", default="origin/main")
    ap.add_argument("--interval", type=int, default=900)
    ap.add_argument("--once", action="store_true")
    a = ap.parse_args()
    if a.once:
        rc, _ = update_once(a)
        return rc
    while True:
        rc, changed = update_once(a)
        if rc:
            return rc
        if changed:
            return fuzzchain.RESTART_UPDATE
        time.sleep(a.interval)


if __name__ == "__main__":
    sys.exit(main())
