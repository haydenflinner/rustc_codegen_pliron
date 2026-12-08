#!/usr/bin/env python3
"""Print the operational state of long-running fuzz services."""
import glob
import json
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "fuzzchain")


def load(path):
    try:
        return json.load(open(path))
    except (OSError, ValueError):
        return None


def age(path):
    try:
        return int(time.time() - os.path.getmtime(path))
    except OSError:
        return None


def running(pid):
    try:
        os.kill(pid, 0)
        return True
    except (OSError, OverflowError):
        return False


def cmdline(pid):
    p = f"/proc/{pid}/cmdline"
    if os.path.exists(p):
        try:
            return open(p, "rb").read().replace(b"\0", b" ").decode(errors="replace").strip()
        except OSError:
            pass
    r = subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True)
    return r.stdout.strip()


def services():
    for path in sorted(glob.glob(os.path.join(OUT, "service-*.pid"))):
        label = os.path.basename(path)[len("service-"):-len(".pid")]
        try:
            pid = int(open(path).read().strip())
        except (OSError, ValueError):
            pid = 0
        live = pid and running(pid)
        print(f"service {label}: pid {pid or '?'} {'running' if live else 'DEAD'}")
        if live:
            print(f"  {cmdline(pid)[:180]}")


def chain_states():
    for path in sorted(glob.glob(os.path.join(OUT, "state-*.json"))):
        label = os.path.basename(path)[len("state-"):-len(".json")]
        st = load(path) or {}
        bits = [f"status {st.get('status', '?')}"]
        if "next" in st:
            bits.append(f"next {st['next']}")
        if "failed_seed" in st:
            bits.append(f"failed_seed {st['failed_seed']}")
        if "rounds" in st:
            bits.append(f"rounds {st['rounds']}")
        old = age(path)
        if old is not None:
            bits.append(f"updated {old}s ago")
        print(f"chain {label}: " + ", ".join(bits))


def updater():
    st = load(os.path.join(OUT, "updater.json"))
    if not st:
        print("updater: no state")
        return
    rev = (st.get("built_rev") or st.get("rev") or "")[:8]
    old = age(os.path.join(OUT, "updater.json"))
    print(f"updater: status {st.get('status', '?')}, rev {rev or '?'}, updated {old}s ago" if old is not None else
          f"updater: status {st.get('status', '?')}, rev {rev or '?'}")


def rafuzz_state():
    path = os.path.join(ROOT, "target", "rafuzz", "state.json")
    st = load(path)
    if not st:
        print("rafuzz: no state")
        return
    print(f"rafuzz: next_seed {st.get('next_seed', '?')}, round {st.get('round', '?')}, clif_offset {st.get('clif_offset', '?')}")


def failures():
    n = len(glob.glob(os.path.join(OUT, "failures", "*")))
    tsv = os.path.join(ROOT, "target", "rafuzz", "failures.tsv")
    ra = sum(1 for _ in open(tsv)) if os.path.exists(tsv) else 0
    print(f"failures: fuzzchain {n}, rafuzz signatures {ra}")


def main():
    services()
    chain_states()
    updater()
    rafuzz_state()
    failures()
    return 0


if __name__ == "__main__":
    sys.exit(main())
