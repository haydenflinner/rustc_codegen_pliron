#!/usr/bin/env python3
"""Measure Hacker's Delight coverage audit: stock rustc+LLVM vs pliron at -O.

Compiles `tests/hd_audit/main.rs` with both backends, verifies every shape's
FNV-1a edge-case hash matches identically, counts static instructions from
`llvm-objdump -d` for straight-line shapes (and records asm for inspection),
and measures exact dynamic instructions per call for loop shapes via
`(I(2N) - I(N)) / N` minus the `__noop` harness baseline using:
  - macOS: `/usr/bin/time -l` (`instructions retired`)
  - Linux: `$PERF` or `perf stat -e instructions:u`

Outputs JSON + Markdown table.
"""

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "tests" / "hd_audit" / "main.rs"


def find_objdump():
    for cand in [
        shutil.which("llvm-objdump"),
        "/opt/homebrew/opt/llvm/bin/llvm-objdump",
        shutil.which("objdump"),
    ]:
        if cand and os.path.exists(cand):
            return cand
    sys.exit("error: no llvm-objdump or objdump found")


def find_perf():
    env_p = os.environ.get("PERF")
    if env_p and os.path.exists(env_p):
        return env_p
    w = shutil.which("perf")
    if w:
        return w
    # NixOS store fallback used on big-vps
    for p in sorted(Path("/nix/store").glob("*-perf-linux-*/bin/perf")):
        return str(p)
    return None


def compile_bin(out_path: Path, backend: str | None, extra_flags: list[str]):
    cmd = ["rustc", "--edition", "2021", "-O"]
    if backend:
        cmd.append(f"-Zcodegen-backend={backend}")
    cmd.extend(extra_flags)
    cmd.extend([str(SRC), "-o", str(out_path)])
    env = os.environ.copy()
    env["RUSTC_ICE"] = str(out_path.parent / "ices")
    Path(env["RUSTC_ICE"]).mkdir(parents=True, exist_ok=True)
    res = subprocess.run(cmd, env=env, capture_output=True, text=True)
    if res.returncode != 0:
        sys.stderr.write(f"compile failed ({' '.join(cmd)}):\n{res.stderr}\n")
        sys.exit(res.returncode)


def parse_check(bin_path: Path) -> dict[str, str]:
    res = subprocess.run([str(bin_path), "check"], capture_output=True, text=True)
    if res.returncode != 0:
        sys.stderr.write(f"check failed on {bin_path}:\n{res.stderr}\n")
        sys.exit(res.returncode)
    out = {}
    for line in res.stdout.strip().splitlines():
        name, h = line.split("\t")
        out[name] = h
    return out


def parse_list(bin_path: Path) -> list[dict]:
    res = subprocess.run([str(bin_path), "list"], capture_output=True, text=True, check=True)
    shapes = []
    for line in res.stdout.strip().splitlines():
        name, cat, kind, hd_ref = line.split("\t")
        shapes.append({"name": name, "category": cat, "kind": kind, "hd_ref": hd_ref})
    return shapes


def find_nm():
    for cand in [
        shutil.which("llvm-nm"),
        "/opt/homebrew/opt/llvm/bin/llvm-nm",
        shutil.which("nm"),
    ]:
        if cand and os.path.exists(cand):
            return cand
    sys.exit("error: no llvm-nm or nm found")


_HEADER_RE = re.compile(r"^[0-9a-fA-F]+\s+<([^>]+)>:\s*$")
_INSN_RE = re.compile(r"^\s*([0-9a-fA-F]+):\s+(.*)$")


def disassemble_symbols(objdump: str, bin_path: Path, wanted: set[str]) -> dict[str, list[str]]:
    # Read symbol table via nm so ICF/MERGEFN-folded aliases all map to the
    # same instruction body.
    nm_bin = find_nm()
    nm_res = subprocess.run([nm_bin, "-n", str(bin_path)], capture_output=True, text=True, check=True)
    addr_to_syms: dict[int, list[str]] = {}
    all_addrs: list[int] = []
    seen_addr: set[int] = set()
    for line in nm_res.stdout.splitlines():
        parts = line.split()
        if len(parts) < 3:
            continue
        addr_s, typ, sym = parts[0], parts[1], parts[2]
        if typ not in ("T", "t"):
            continue
        try:
            addr = int(addr_s, 16)
        except ValueError:
            continue
        if addr not in seen_addr:
            seen_addr.add(addr)
            all_addrs.append(addr)
        norm = sym[1:] if sym.startswith("_") and sym[1:] in wanted else sym
        if norm in wanted:
            addr_to_syms.setdefault(addr, []).append(norm)
    all_addrs.sort()
    wanted_ranges: list[tuple[int, int, list[str]]] = []
    for idx, a in enumerate(all_addrs):
        if a not in addr_to_syms:
            continue
        end = all_addrs[idx + 1] if idx + 1 < len(all_addrs) else a + 0x10000
        wanted_ranges.append((a, end, addr_to_syms[a]))

    res = subprocess.run([objdump, "-d", str(bin_path)], capture_output=True, text=True, check=True)
    funcs: dict[str, list[str]] = {n: [] for _, _, syms in wanted_ranges for n in syms}
    r_idx = 0
    for line in res.stdout.splitlines():
        mi = _INSN_RE.match(line)
        if not mi:
            continue
        addr = int(mi.group(1), 16)
        while r_idx < len(wanted_ranges) and addr >= wanted_ranges[r_idx][1]:
            r_idx += 1
        if r_idx >= len(wanted_ranges):
            break
        start, end, syms = wanted_ranges[r_idx]
        if addr < start or addr >= end:
            continue
        body = mi.group(2)
        parts = body.split("\t")
        if len(parts) >= 2:
            asm = " ".join(p.strip() for p in parts[1:] if p.strip())
        else:
            asm = body.strip()
        if asm.startswith(".word") or asm.startswith(".byte"):
            continue
        for s in syms:
            funcs[s].append(asm)
    return funcs


def is_nop_or_pad(asm: str, arch: str) -> bool:
    mnem = asm.split()[0].lower() if asm else ""
    if mnem in ("nop", "endbr64", "ud2", "int3", "udf", "brk", "csnop"):
        return True
    if arch == "x86_64" and mnem.startswith("nop"):
        return True
    return False


def count_static(insns: list[str], arch: str) -> dict:
    # Strip trailing padding nops/int3/ud2 after the function body.
    trimmed = list(insns)
    while trimmed and is_nop_or_pad(trimmed[-1], arch):
        trimmed.pop()
    non_nop = [x for x in trimmed if not is_nop_or_pad(x, arch)]
    return {"raw": len(trimmed), "non_nop": len(non_nop), "insns": trimmed}


def run_with_insns(cmd: list[str], is_linux: bool, perf_bin: str | None) -> tuple[int, str]:
    if not is_linux:
        res = subprocess.run(["/usr/bin/time", "-l", *cmd], capture_output=True, text=True)
        if res.returncode != 0:
            sys.stderr.write(f"run failed ({' '.join(cmd)}): {res.stderr}\n")
            sys.exit(res.returncode)
        m = re.search(r"(\d+)\s+instructions retired", res.stderr)
        if not m:
            sys.exit(f"no 'instructions retired' in time -l output:\n{res.stderr}")
        return int(m.group(1)), res.stdout.strip()
    else:
        if not perf_bin:
            sys.exit("error: perf not found on Linux")
        res = subprocess.run(
            [perf_bin, "stat", "-x,", "-e", "instructions:u", "--", *cmd],
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            sys.stderr.write(f"perf failed ({' '.join(cmd)}): {res.stderr}\n")
            sys.exit(res.returncode)
        for line in res.stderr.splitlines():
            parts = line.split(",")
            if len(parts) >= 3 and "instructions" in parts[2]:
                val = parts[0].strip()
                if val.isdigit():
                    return int(val), res.stdout.strip()
        sys.exit(f"no instructions count in perf output:\n{res.stderr}")


def measure_dynamic_per_call(
    bin_path: Path, name: str, iters: int, noop_per_call: float, is_linux: bool, perf_bin: str | None
) -> tuple[float, str]:
    # Median of 3 deltas to guard against occasional OS interrupts.
    deltas = []
    ck_out = ""
    for _ in range(3):
        i1, c1 = run_with_insns([str(bin_path), "bench", name, str(iters)], is_linux, perf_bin)
        i2, c2 = run_with_insns([str(bin_path), "bench", name, str(2 * iters)], is_linux, perf_bin)
        if c1 == c2:
            pass
        ck_out = c2
        deltas.append((i2 - i1) / float(iters) - noop_per_call)
    deltas.sort()
    return deltas[1], ck_out


def measure_noop(bin_path: Path, sym: str, iters: int, is_linux: bool, perf_bin: str | None) -> float:
    deltas = []
    for _ in range(3):
        i1, _ = run_with_insns([str(bin_path), "bench", sym, str(iters)], is_linux, perf_bin)
        i2, _ = run_with_insns([str(bin_path), "bench", sym, str(2 * iters)], is_linux, perf_bin)
        deltas.append((i2 - i1) / float(iters))
    deltas.sort()
    # Subtract 1 for the `hd_noop_*` body (`ret` = 1 insn) so the returned
    # baseline represents pure harness overhead excluding the callee body.
    return deltas[0] - 1.0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--backend", required=True, help="path to librustc_codegen_pliron.{dylib,so}")
    ap.add_argument("--outdir", default=str(ROOT / "target" / "hd-audit-run"))
    ap.add_argument("--iters", type=int, default=500000)
    ap.add_argument("--json", help="write JSON results here")
    ap.add_argument("--asm-dir", help="optional dir to dump per-side disassembly")
    ap.add_argument("--extra-flag", action="append", default=[])
    args = ap.parse_args()

    out = Path(args.outdir)
    out.mkdir(parents=True, exist_ok=True)
    objdump = find_objdump()
    is_linux = platform.system() == "Linux"
    arch = platform.machine()
    perf_bin = find_perf() if is_linux else None

    llvm_bin = out / "hd_llvm"
    pliron_bin = out / "hd_pliron"

    print(f"[hd_audit] arch={arch} os={platform.system()} objdump={objdump} perf={perf_bin}", file=sys.stderr)
    print("[hd_audit] compiling stock LLVM...", file=sys.stderr)
    compile_bin(llvm_bin, None, args.extra_flag)
    print(f"[hd_audit] compiling pliron ({args.backend})...", file=sys.stderr)
    compile_bin(pliron_bin, args.backend, args.extra_flag)

    print("[hd_audit] checking correctness...", file=sys.stderr)
    h_llvm = parse_check(llvm_bin)
    h_pliron = parse_check(pliron_bin)
    mismatches = []
    for k in sorted(set(h_llvm) | set(h_pliron)):
        if h_llvm.get(k) != h_pliron.get(k):
            mismatches.append((k, h_llvm.get(k), h_pliron.get(k)))
    if mismatches:
        print("CORRECTNESS MISMATCH DETECTED:", file=sys.stderr)
        for k, a, b in mismatches:
            print(f"  {k}: llvm={a} pliron={b}", file=sys.stderr)
        sys.exit(2)
    print(f"[hd_audit] correctness OK: {len(h_llvm)}/{len(h_llvm)} shapes identical", file=sys.stderr)

    shapes = parse_list(llvm_bin)
    wanted = {s["name"] for s in shapes}

    print("[hd_audit] disassembling...", file=sys.stderr)
    asm_llvm = disassemble_symbols(objdump, llvm_bin, wanted)
    asm_pliron = disassemble_symbols(objdump, pliron_bin, wanted)

    missing_l = sorted(wanted - set(asm_llvm))
    missing_p = sorted(wanted - set(asm_pliron))
    if missing_l or missing_p:
        sys.exit(f"missing symbols: llvm={missing_l} pliron={missing_p}")

    if args.asm_dir:
        ad = Path(args.asm_dir)
        ad.mkdir(parents=True, exist_ok=True)
        for s in shapes:
            n = s["name"]
            (ad / f"{n}.llvm.s").write_text("\n".join(asm_llvm[n]) + "\n")
            (ad / f"{n}.pliron.s").write_text("\n".join(asm_pliron[n]) + "\n")

    print(f"[hd_audit] measuring dynamic loop counts (iters={args.iters})...", file=sys.stderr)
    noop_u64_l = measure_noop(llvm_bin, "__noop_u64", args.iters, is_linux, perf_bin)
    noop_u64_p = measure_noop(pliron_bin, "__noop_u64", args.iters, is_linux, perf_bin)
    noop_u32_l = measure_noop(llvm_bin, "__noop_u32", args.iters, is_linux, perf_bin)
    noop_u32_p = measure_noop(pliron_bin, "__noop_u32", args.iters, is_linux, perf_bin)
    print(
        f"[hd_audit] noop harness/call (excl. ret): u64 L={noop_u64_l:.2f} P={noop_u64_p:.2f} | "
        f"u32 L={noop_u32_l:.2f} P={noop_u32_p:.2f}",
        file=sys.stderr,
    )
    cal_l, _ = measure_dynamic_per_call(llvm_bin, "hd_isolate_lowbit", args.iters, noop_u64_l, is_linux, perf_bin)
    cal_p, _ = measure_dynamic_per_call(pliron_bin, "hd_isolate_lowbit", args.iters, noop_u64_p, is_linux, perf_bin)
    print(f"[hd_audit] calibration hd_isolate_lowbit dyn: L={cal_l:.2f} P={cal_p:.2f}", file=sys.stderr)

    u64_loops = {"hd_lowbit_loop"}

    results = []
    for s in shapes:
        n = s["name"]
        st_l = count_static(asm_llvm[n], arch)
        st_p = count_static(asm_pliron[n], arch)
        row = {
            **s,
            "hash": h_llvm[n],
            "llvm_static": st_l["non_nop"],
            "pliron_static": st_p["non_nop"],
            "llvm_static_raw": st_l["raw"],
            "pliron_static_raw": st_p["raw"],
            "llvm_dyn": None,
            "pliron_dyn": None,
            "llvm_asm": st_l["insns"],
            "pliron_asm": st_p["insns"],
        }
        if s["kind"] == "loop":
            nl = noop_u64_l if n in u64_loops else noop_u32_l
            np_ = noop_u64_p if n in u64_loops else noop_u32_p
            dl, cl = measure_dynamic_per_call(llvm_bin, n, args.iters, nl, is_linux, perf_bin)
            dp, cp = measure_dynamic_per_call(pliron_bin, n, args.iters, np_, is_linux, perf_bin)
            if cl != cp:
                print(f"BENCH CHECKSUM MISMATCH on {n}: llvm={cl} pliron={cp}", file=sys.stderr)
                sys.exit(2)
            row["llvm_dyn"] = round(dl, 2)
            row["pliron_dyn"] = round(dp, 2)
            diff = dp - dl
            # For dynamic counts, within ±0.5 insn/call is measurement noise (parity).
            if abs(diff) <= 0.5:
                verdict = "parity"
            elif diff < 0:
                verdict = "pliron wins"
            else:
                verdict = "pliron loses"
        else:
            diff = st_p["non_nop"] - st_l["non_nop"]
            if diff == 0:
                verdict = "parity"
            elif diff < 0:
                verdict = "pliron wins"
            else:
                verdict = "pliron loses"
        row["delta"] = round(diff, 2) if s["kind"] == "loop" else int(diff)
        row["verdict"] = verdict
        results.append(row)

    payload = {
        "arch": arch,
        "os": platform.system(),
        "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
        "backend": args.backend,
        "iters": args.iters,
        "noop_u64_llvm": round(noop_u64_l, 2),
        "noop_u64_pliron": round(noop_u64_p, 2),
        "noop_u32_llvm": round(noop_u32_l, 2),
        "noop_u32_pliron": round(noop_u32_p, 2),
        "cal_isolate_lowbit_llvm": round(cal_l, 2),
        "cal_isolate_lowbit_pliron": round(cal_p, 2),
        "correctness": f"{len(h_llvm)}/{len(h_llvm)} OK",
        "results": results,
    }
    if args.json:
        Path(args.json).write_text(json.dumps(payload, indent=2) + "\n")

    print(f"\n{'shape':<24} {'kind':<8} {'LLVM':>7} {'pliron':>7} {'delta':>7}  verdict")
    print("-" * 74)
    counts = {"parity": 0, "pliron wins": 0, "pliron loses": 0}
    for r in results:
        counts[r["verdict"]] += 1
        lv = f"{r['llvm_dyn']:.1f}" if r["kind"] == "loop" else str(r["llvm_static"])
        pv = f"{r['pliron_dyn']:.1f}" if r["kind"] == "loop" else str(r["pliron_static"])
        dv = f"{r['delta']:+.1f}" if r["kind"] == "loop" else f"{r['delta']:+d}"
        print(f"{r['name']:<24} {r['kind']:<8} {lv:>7} {pv:>7} {dv:>7}  {r['verdict']}")
    print("-" * 74)
    print(f"Totals ({arch}): parity={counts['parity']} wins={counts['pliron wins']} loses={counts['pliron loses']}")


if __name__ == "__main__":
    main()
