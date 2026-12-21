#!/usr/bin/env python3
"""sameout.py CRATES ENVS -- are a scheduling/allocator knob's outputs byte-identical?

Compiles each ctime.py input in CRATES (comma list) once per env in ENVS
(`;`-separated, each `K=V+K2=V2`, empty = default) with the release
dylib and hashes every output. A linked dylib (serde-derive) is hashed
by section contents: its link metadata holds temporary paths. Prints
`SAME` or `DIFF` per crate.

  harness/heapprof/sameout.py regex-syntax,syn ";PLIRON_CGU_IOPS=60000;PLIRON_CGU_INFLIGHT=1+PLIRON_CGU_ACAP=1"

DYLIB=<path> overrides target/release/librustc_codegen_pliron.dylib.
"""
import hashlib, os, subprocess, sys, tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "harness"))
import ctime  # noqa: E402

DY = os.environ.get("DYLIB") or os.path.join(ROOT, "target/release/librustc_codegen_pliron." + ("dylib" if sys.platform == "darwin" else "so"))
SECTIONS = ["__text", "__const", "__data", "__eh_frame", "__gcc_except_tab", "__cstring",
            ".text", ".rodata", ".data", ".eh_frame", ".gcc_except_table"]


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    crates = sys.argv[1].split(",")
    envs = [dict(kv.split("=", 1) for kv in e.split("+") if kv) for e in sys.argv[2].split(";")]
    ins = ctime.inputs()
    objdump = ctime._llvm_tool("llvm-objdump")
    bad = 0
    for c in crates:
        hs = []
        for e in envs:
            tmp = tempfile.mkdtemp(prefix="sameout")
            env = dict(os.environ, RUSTUP_TOOLCHAIN=ctime.TOOLCHAIN, RUSTC_ICE=os.path.join(ROOT, "target/ices"),
                       **(ctime._INPUT_ENV.get(c) or {}), **e)
            subprocess.run([ctime.RUSTC, "-O", "--out-dir", tmp] + ins[c] + ["-Zcodegen-backend=" + DY],
                           env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            h = hashlib.sha256()
            for f in sorted(os.listdir(tmp)):
                h.update(f.encode())
                fp = os.path.join(tmp, f)
                if f.endswith((".dylib", ".so")):
                    out = subprocess.run([objdump, "-s"] + [f"--section={s}" for s in SECTIONS] + [fp],
                                         capture_output=True).stdout
                    h.update(out.split(b"\n", 2)[-1])  # drop the header line naming the path
                else:
                    h.update(open(fp, "rb").read())
            hs.append(h.hexdigest()[:12])
        same = len(set(hs)) == 1
        bad += not same
        print(c, hs, "SAME" if same else "DIFF", flush=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
