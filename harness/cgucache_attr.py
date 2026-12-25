#!/usr/bin/env python3
"""Why did a warm build miss the CGU tier? Diff two builds' attribution traces.

  harness/cgucache_attr.py BASE.log EDIT.log [--keys N]

Both logs come from builds with `PLIRON_CGUCACHE_PARTS=1
PLIRON_TRACE=pliron::cgucache` (editsweep keeps them: `base.log` is the
unedited warm build, `eN.warm.log` the edited one). Each CGU of the edited
build is classified:

  hit B          replayed
  A: rename      same module bytes (`ir=`) and key A parts as a base CGU,
                 other name
  A: residue/cfg same module bytes, another part of key A moved. On ELF and
                 COFF the residue hashes the CGU name (the object's file
                 symbol), so a CGU rustc renumbered reads this way
  A: ir          its module bytes changed: the edit, what it inlines, or the
                 repartitioner moving items in or out (partition churn)
  B: ord         key A hit, but its ordinal moved (ordinals follow rustc's
                 size order), so it adopts from another set of CGUs
  hit B (other entry), B: miss (other entry)
                 key A matches no base CGU but an entry an earlier build
                 stored (an editsweep keeps one cache for all its edits)
  B: facts       key A hit, same ordinal: queried facts changed; the keys
                 whose merged facts differ are listed with the ordinals that
                 published them

A B kind ends in `(same out)` when the output hash (`attrOut`: object, IR
and assembly text) equals the base CGU's: the facts that moved key B did
not change what was compiled. A renamed ELF CGU never reads `same out` (the
name is in its object).

A renamed CGU is not cheap to replay: its file symbol's string sits in a
string table the `object` crate sorts by reversed suffix, so other symbols'
name offsets depend on the CGU name too, and its ordinal moves with the
rename (history 2026-12-25-linux-edit-cascade).
"""
import re
import sys
from collections import defaultdict


def parse(path):
    cgus = defaultdict(lambda: {"q": {}})
    for line in open(path, errors="replace"):
        m = re.search(r"cgucache-parts (\S+) residue=(\S+) cfg=(\S+) ir=(\S+)", line)
        if m:
            c = cgus[m.group(1)]
            c["residue"], c["cfg"], c["ir"] = m.group(2), m.group(3), m.group(4)
            continue
        m = re.search(r"cgucache-attrB (\S+) ord=(\d+) a=(\S+) b=(\S+)", line)
        if m:
            c = cgus[m.group(1)]
            c["ord"], c["a"], c["b"] = int(m.group(2)), m.group(3), m.group(4)
            continue
        m = re.search(r"cgucache-attrQ (\S+) (\S+) (\S+) from=(\S*) ty=", line)
        if m:
            cgus[m.group(1)]["q"][m.group(2)] = (m.group(3), m.group(4))
            continue
        m = re.search(r"cgucache-attrOut (\S+) out=(\S+)", line)
        if m:
            cgus[m.group(1)]["out"] = m.group(2)
            continue
        m = re.search(r"cgucache-(hitB|miss|hitA) (\S+)", line)
        if m:
            cgus[m.group(2)][m.group(1)] = True
    return dict(cgus)


def main():
    args = sys.argv[1:]
    nkeys = 6
    if "--keys" in args:
        i = args.index("--keys")
        nkeys = int(args[i + 1])
        del args[i:i + 2]
    base, edit = parse(args[0]), parse(args[1])
    by_a = {c.get("a"): n for n, c in base.items()}
    by_ir = defaultdict(list)
    for n, c in base.items():
        by_ir[c.get("ir")].append(n)
    rows = defaultdict(int)
    for n in sorted(edit, key=lambda n: edit[n].get("ord", 0)):
        c = edit[n]
        if "ord" not in c:
            continue
        if c.get("hitB") and c.get("a") not in by_a:
            kind, detail = "hit B (other entry)", "stored by another build than the base"
        elif c.get("hitA") and c.get("a") not in by_a:
            kind, detail = "B: miss (other entry)", "key A stored by another build than the base"
        elif c.get("a") in by_a:
            bn = by_a[c["a"]]
            b = base[bn]
            if c.get("b") == b.get("b"):
                kind = "hit B"
                detail = ""
            elif c["ord"] != b["ord"]:
                kind = "B: ord" + (" (same out)" if c.get("out") and c.get("out") == b.get("out") else "")
                detail = f"ord {b['ord']} -> {c['ord']}"
            else:
                kind = "B: facts" + (" (same out)" if c.get("out") and c.get("out") == b.get("out") else "")
                diff = [k for k in set(c["q"]) | set(b["q"]) if c["q"].get(k, ("-",))[0] != b["q"].get(k, ("-",))[0]]
                detail = f"{len(diff)} of {len(c['q'])} keys:"
                for k in sorted(diff)[:nkeys]:
                    detail += f"\n      {k} from base {b['q'].get(k, ('', '-'))[1]} edit {c['q'].get(k, ('', '-'))[1]}"
        else:
            same_ir = [m for m in by_ir.get(c.get("ir"), [])]
            if same_ir:
                b = base[same_ir[0]]
                if b.get("residue") == c.get("residue") and b.get("cfg") == c.get("cfg"):
                    kind, detail = "A: rename", f"was {same_ir[0]}"
                else:
                    kind, detail = "A: residue/cfg", f"was {same_ir[0]}"
            else:
                kind, detail = "A: ir", ""
        rows[kind] += 1
        print(f"ord {c['ord']:3d} {n:40s} {kind:12s} {detail}")
    print("summary: " + ", ".join(f"{k} {v}" for k, v in sorted(rows.items())))


if __name__ == "__main__":
    main()
