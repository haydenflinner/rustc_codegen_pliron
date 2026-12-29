#!/usr/bin/env -S python3 -I
"""Render CI benchmark results (ctime-v3, popular-10, smoke/CRT-free checks)
into a readable Markdown parity summary for $GITHUB_STEP_SUMMARY and artifacts.

Usage:
  harness/ci_summary.py --title "Linux x86-64" [--ctime FILE] [--popular FILE]
                        [--checks FILE] [--out MD]
"""
import argparse, datetime, json, os, sys


def fmt_x(v, digits=3):
    return f"**{v:.{digits}f}x**" if isinstance(v, (int, float)) else "-"


def fmt_ms(s):
    return f"{s * 1000:.0f} ms" if isinstance(s, (int, float)) else "-"


def render(title, ctime_path, popular_path, checks_path):
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    sha = os.environ.get("GITHUB_SHA", "")[:8] or "local"
    lines = [f"# Parity Benchmark Summary — {title}", "", f"- Commit: `{sha}` ({now})"]

    ct = json.load(open(ctime_path)) if ctime_path and os.path.isfile(ctime_path) else None
    pop = json.load(open(popular_path)) if popular_path and os.path.isfile(popular_path) else None
    chk = json.load(open(checks_path)) if checks_path and os.path.isfile(checks_path) else None

    # Headline scorecard bullets
    if ct:
        gm = ct.get("geomean", {})
        n = len(ct.get("rows", []))
        lines.append(
            f"- Compile (`{ct.get('schema', 'ctime')}`, {n} inputs, {ct.get('profile', 'release')}, "
            f"med/{ct.get('runs', '?')}): **CMP {fmt_x(gm.get('cmp'))}** | "
            f"**MEM {fmt_x(gm.get('mem'))}** | **SIZ {fmt_x(gm.get('siz'))}**"
        )
    if pop:
        gm = pop.get("geomean", {})
        crates = pop.get("crates", {})
        ok_n = sum(1 for v in crates.values() if not v.get("build_failed") and not v.get("mismatch"))
        tot_n = len(crates)
        parts = []
        if gm.get("ins"):
            parts.append(f"instr {fmt_x(gm['ins'], 4)}")
        if gm.get("cyc"):
            parts.append(f"cycles {fmt_x(gm['cyc'], 4)}")
        if gm.get("wall"):
            parts.append(f"wall {fmt_x(gm['wall'], 4)}")
        mode = "PMU + wall" if gm.get("ins") else "wall-clock only (runner VM has no PMU)"
        lines.append(
            f"- Popular crates (`{ok_n}/{tot_n}` built & checksum-verified, {pop.get('rounds', '?')} interleaved rounds, {mode}): "
            + (" | ".join(parts) if parts else "no crates completed")
        )
    if chk:
        passed = sum(1 for r in chk.get("checks", []) if r.get("ok"))
        total = len(chk.get("checks", []))
        lines.append(f"- Smoke / platform checks: **{passed}/{total} passed**")

    # Checks table
    if chk and chk.get("checks"):
        lines += ["", "## Platform & Smoke Checks", "", "| Check | Status | Duration | Notes |", "|---|---|---:|---|"]
        for r in chk["checks"]:
            st = "PASS" if r.get("ok") else "FAIL"
            dur = f"{r['seconds']:.1f}s" if isinstance(r.get("seconds"), (int, float)) else "-"
            note = (r.get("note") or "").replace("|", "\\|").replace("\n", " ")[:120]
            lines.append(f"| `{r['name']}` | **{st}** | {dur} | {note} |")

    # Popular crates table
    if pop and pop.get("crates"):
        has_pmu = any(v.get("pmu") for v in pop["crates"].values())
        lines += ["", "## Popular Crates Runtime (pliron / LLVM)", ""]
        if has_pmu:
            lines += [
                "| Crate | LLVM instr M | pliron instr M | instr ratio | LLVM ms | pliron ms | wall ratio | spread | status |",
                "|---|---:|---:|---:|---:|---:|---:|---:|---|",
            ]
        else:
            lines += [
                "| Crate | LLVM ms | pliron ms | wall ratio | spread | status |",
                "|---|---:|---:|---:|---:|---|",
            ]
        for name, v in pop["crates"].items():
            if v.get("build_failed"):
                st = f"BUILD FAIL ({','.join(v['build_failed'])})"
                if has_pmu:
                    lines.append(f"| `{name}` | - | - | - | - | - | - | - | **{st}** |")
                else:
                    lines.append(f"| `{name}` | - | - | - | - | **{st}** |")
                continue
            lm, pm = v["median"]["llvm"], v["median"]["pliron"]
            wr = pm["ns"] / lm["ns"] if lm.get("ns") else None
            sp = f"{v['spread']['pliron'] * 100:.1f}%"
            st = "MISMATCH" if v.get("mismatch") else "OK"
            if has_pmu:
                ir = pm["ins_min"] / lm["ins_min"] if lm.get("ins_min") else None
                lines.append(
                    f"| `{name}` | {lm['ins_min']/1e6:.2f} | {pm['ins_min']/1e6:.2f} | {fmt_x(ir, 4)} | "
                    f"{lm['ns']/1e6:.2f} | {pm['ns']/1e6:.2f} | {fmt_x(wr, 4)} | {sp} | {st} |"
                )
            else:
                lines.append(
                    f"| `{name}` | {lm['ns']/1e6:.2f} | {pm['ns']/1e6:.2f} | {fmt_x(wr, 4)} | {sp} | {st} |"
                )

    # ctime table
    if ct and ct.get("rows"):
        lines += ["", f"## Compile Time (`{ct.get('schema', 'ctime')}`)", ""]
        lines += [
            "| Input | Shape | LLVM | pliron | CMP | MEM | SIZ |",
            "|---|---|---:|---:|---:|---:|---:|",
        ]
        for r in ct["rows"]:
            lines.append(
                f"| `{r['input']}` | {r.get('shape', '')} | {fmt_ms(r.get('llvm_s'))} | "
                f"{fmt_ms(r.get('pliron_s'))} | {fmt_x(r.get('ratio'), 2)} | "
                f"{fmt_x(r.get('rss_ratio'), 2)} | {fmt_x(r.get('size_ratio'), 2)} |"
            )
        sg = ct.get("subset_geomeans", {})
        if sg:
            sub = " | ".join(
                f"`{k}` CMP {fmt_x(v.get('cmp'))} / MEM {fmt_x(v.get('mem'))} / SIZ {fmt_x(v.get('siz'))}"
                for k, v in sg.items()
            )
            lines += ["", f"Subsets: {sub}"]

    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--title", required=True)
    ap.add_argument("--ctime", default="")
    ap.add_argument("--popular", default="")
    ap.add_argument("--checks", default="")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    md = render(a.title, a.ctime, a.popular, a.checks)
    if a.out:
        os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
        open(a.out, "w", encoding="utf-8").write(md)
    summary_env = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_env:
        with open(summary_env, "a", encoding="utf-8") as f:
            f.write(md + "\n")
    sys.stdout.write(md)


if __name__ == "__main__":
    main()
