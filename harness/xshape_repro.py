#!/usr/bin/env python3
"""Mixed-population contamination: prime 1-CGU with a 1200-fn crate, then
consume 16-CGU with a 2400-fn superset crate (first 1200 fns identical,
same crate name). Windows-msvc target on big-vps."""
import os, re, subprocess, sys, time

RUSTPIN = "/persist/pliron/nix/rust-pinned/bin"
GCCW = "/nix/store/ifybrwbk9v444cbc1nw2w40l7dfkxpjd-gcc-wrapper-16.2.0/bin"
DLL = "/persist/pliron/rustc_codegen_pliron/target/release/librustc_codegen_pliron.so"
PROJ = "/tmp/xwin"
CACHE = "/tmp/xwin-cache-mix"

def gen_leaf(path, n, seed=7):
    import random
    rng = random.Random(seed)
    fns = []
    for i in range(n):
        a2, b2, k2 = rng.getrandbits(32), rng.getrandbits(32), rng.randrange(1, 32)
        body = f"x.wrapping_mul(0x{a2:08x}).rotate_right({k2}) ^ 0x{b2:08x}"
        if i % 4 == 1:
            body = f"({body}).wrapping_add(COUNTER.load(Ordering::Relaxed))"
        if i % 5 == 2:
            body = f"({body}).wrapping_add(unsafe {{ TLSLOT }})"
        if i and rng.random() < 0.25:
            body = f"({body}).wrapping_add(f{i - 1:05}(x))"
        fns.append(f"#[inline(never)]\npub fn f{i:05}(x: u64) -> u64 {{ {body} }}")
    stmts = " ".join(f"s = s.wrapping_add(f{i:05}(x));" for i in range(n))
    with open(path, "w") as f:
        f.write(f"""#![feature(thread_local)]
use std::sync::atomic::{{AtomicU64, Ordering}};
pub static COUNTER: AtomicU64 = AtomicU64::new(0);
pub static PLAIN: u64 = 7;
#[thread_local]
pub static mut TLSLOT: u64 = 3;
{chr(10).join(fns)}
pub fn probe(_x: u64) -> u64 {{ 0 }}
pub fn total(x: u64) -> u64 {{ let mut s = 0u64; {stmts} s }}
fn main() {{ std::process::exit((total(3) + probe(1)) as u8 as i32); }}
""")

def phase(cgu, tag):
    env = dict(os.environ)
    env["PATH"] = f"{RUSTPIN}:{GCCW}:" + env["PATH"]
    env.update({
        "RUSTFLAGS": f"-Zcodegen-backend={DLL}",
        "RUSTC_WRAPPER": "",
        "PLIRON_STEPCACHE": "1",
        "PLIRON_CACHE_DIR": CACHE,
        "PLIRON_CACHE_LOG": "1",
        "RUSTC_ICE": "/tmp/xwin-ice",
    })
    os.utime(os.path.join(PROJ, "src", "main.rs"), None)
    t0 = time.time()
    r = subprocess.run(
        ["cargo", "rustc", "--release", "--target", "x86_64-pc-windows-msvc",
         "-Zbuild-std=core,alloc,std", "--", f"-Ccodegen-units={cgu}"],
        capture_output=True, text=True, env=env, cwd=PROJ)
    dt = time.time() - t0
    rows = {}
    for line in r.stderr.splitlines():
        m = re.search(r"stepcache (\S+)", line)
        if m:
            rows[m.group(1)] = rows.get(m.group(1), 0) + 1
    print(f"[{tag}] rc={r.returncode} t={dt:.1f}s rows={dict(sorted(rows.items()))}")
    for line in r.stderr.splitlines():
        if "wild data ref" in line or "uen-fail" in line or "panicked at" in line:
            print("  ERR:", line.strip()[:230])
    return r

subprocess.run(["rm", "-rf", CACHE])
gen_leaf(os.path.join(PROJ, "src", "main.rs"), 1200)
phase(1, "prime-1200-1cgu")
gen_leaf(os.path.join(PROJ, "src", "main.rs"), 2400)
r2 = phase(16, "consume-2400-16cgu")
crashed = any("wild data ref" in l or "panicked" in l for l in r2.stderr.splitlines())
print("CRASH REPRODUCED" if crashed else "no crash")
