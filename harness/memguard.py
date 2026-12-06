"""Shared low-intensity background resource guard.

`check` returns `(action, why)`: `ok` to start work, `wait` to stand down
while the machine is busy, or `stop` for a disk condition that waiting will
not safely fix. Memory pressure uses macOS `memory_pressure`'s system-wide
free percentage; on platforms without it there is no memory constraint.
"""
import os
import re
import shutil
import subprocess
import sys


def memory_free_percent():
    if sys.platform != "darwin":
        return None
    try:
        out = subprocess.check_output(["memory_pressure"], text=True,
                                      stderr=subprocess.DEVNULL, timeout=3)
    except (OSError, subprocess.SubprocessError):
        return None
    m = re.search(r"System-wide memory free percentage:\s*([0-9]+)%", out)
    return int(m.group(1)) if m else None


def swap_free_percent():
    if sys.platform != "darwin":
        return None
    try:
        out = subprocess.check_output(["sysctl", "vm.swapusage"], text=True,
                                      stderr=subprocess.DEVNULL, timeout=3)
    except (OSError, subprocess.SubprocessError):
        return None
    nums = re.findall(r"=\s*([0-9]+(?:\.[0-9]+)?)M", out)
    if len(nums) < 3:
        return None
    total, free = float(nums[0]), float(nums[2])
    return 100.0 * free / total if total else None


def load1():
    try:
        return os.getloadavg()[0]
    except OSError:
        return 0.0


def check(root, min_disk_gb=10.0, max_load=0.0, min_memfree=0, min_swapfree=0):
    free = shutil.disk_usage(root).free / (1 << 30)
    if free < min_disk_gb:
        return "stop", f"disk free {free:.1f}GiB below {min_disk_gb:g}GiB floor"
    load = load1()
    if max_load and load > max_load:
        return "wait", f"load1 {load:.1f} above {max_load:g}"
    mem = memory_free_percent()
    if min_memfree and mem is not None and mem < min_memfree:
        return "wait", f"memory free {mem}% below {min_memfree}%"
    swap = swap_free_percent()
    if min_swapfree and swap is not None and swap < min_swapfree:
        return "wait", f"swap free {swap:.0f}% below {min_swapfree}%"
    detail = f"disk {free:.1f}GiB load1 {load:.1f}"
    if mem is not None:
        detail += f" memfree {mem}%"
    if swap is not None:
        detail += f" swapfree {swap:.0f}%"
    return "ok", detail
