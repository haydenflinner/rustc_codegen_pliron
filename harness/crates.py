#!/usr/bin/env -S python3 -I
# r[verify model.equiv]
# r[verify verify.crates.pliron-only]
# r[verify verify.crates.modes]
"""Run popular crates' own test suites under stock rustc and pliron; report
pliron-only failures.

  harness/crates.py [--tier 1] [--only a,b] [--debug] [--jobs N] [--timeout S]

Each pinned crate's published source is fetched once from static.crates.io
into target/crates/src/<name>-<ver>/ (a `[workspace]` stanza keeps cargo
from adopting it into ours), then `cargo test --release --no-fail-fast` runs
twice: stock, and with the pliron backend. With `--deps pliron` that is
RUSTFLAGS *and* RUSTDOCFLAGS, so dependencies and doc-tests go through pliron
too; the default `--deps stock` builds dependencies with stock rustc and only
the crate's own code with pliron (doc-tests stay stock). Each side shares one target dir across
crates; cargo doesn't track the backend dylib or `PLIRON_*` variables, so the
pliron side gets the keyed copy of harness/backend_path.py: its path changes
with the dylib's contents and the knobs, and cargo then recompiles what was
built with it. `--release` by default: the optimizer is where
miscompiles live (bevy_math's rect_union_pt, 2026-10-21).

Outputs target/crates/report.md (+ report.json, per-crate logs). For a
pliron-only failure, narrow it with harness/fnbisect.py using the printed
repro (touch the crate's src/lib.rs so cargo rebuilds just that crate), then
PLIRON_DIFFCHECK=step PLIRON_DIFFCHECK_FN=<fn> to name the pass.
"""
import argparse, hashlib, json, os, re, shutil, subprocess, sys, tarfile, time, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "harness"))  # `-I` leaves the script dir out
import backend_path

OUT = os.path.join(ROOT, "target", "crates")
TOOLCHAIN = "nightly-2026-12-19"
PLUS_TC = [f"+{TOOLCHAIN}"] if shutil.which("rustup") else []

# (name, version, extra cargo-test args, tier[, git]). Pinned 2026-10-21;
# bump deliberately so a new failure means a compiler change, not a crate
# one. `git = (url, tag)`: the published package lacks its test data or
# test-only path deps, so build from the tagged repo (`-p name` from its
# root; the repo's own workspace stays intact).
REGEX_GIT = "https://github.com/rust-lang/regex"
# git spec flag: the args select packages themselves — no `-p name`.
WS = "ws"
CRATES = [
    ("ryu", "1.0.23", [], 1),
    ("itoa", "1.0.18", [], 1),
    ("lexical-core", "1.0.6", [], 1),
    ("memchr", "2.8.3", [], 1),
    ("aho-corasick", "1.1.5", [], 1),
    ("regex-syntax", "0.8.11", [], 1),
    ("regex-automata", "0.4.18", [], 1, (REGEX_GIT, "regex-automata-0.4.18")),
    ("regex", "1.13.1", [], 1, (REGEX_GIT, "1.13.1")),
    ("hashbrown", "0.17.1", [], 1),
    ("indexmap", "2.14.2", [], 1),
    ("smallvec", "1.16.3", [], 1),
    ("bytes", "1.12.1", [], 1),
    ("num-traits", "0.2.19", [], 1),
    ("num-bigint", "0.5.1", [], 1),
    ("libm", "0.2.16", [], 1),
    ("sha2", "0.11.1", [], 1),
    ("blake3", "1.8.7", [], 1, ("https://github.com/BLAKE3-team/BLAKE3", "1.8.7")),
    ("crc32fast", "1.5.3", [], 1),
    ("miniz_oxide", "0.9.1", [], 1),
    ("png", "0.18.1", [], 1),
    ("unicode-normalization", "0.1.26", [], 1),
    ("lz4_flex", "0.14.2", [], 1),
    ("rustfft", "6.4.1", [], 1),
    ("serde_json", "1.0.154", [], 1),
    # Tier 2: atomics, threads, async, heavier generics.
    ("crossbeam-utils", "0.8.23", [], 2),
    ("crossbeam-epoch", "0.9.21", [], 2),
    ("crossbeam-deque", "0.8.8", [], 2),
    ("crossbeam-queue", "0.3.14", [], 2),
    ("crossbeam-channel", "0.5.17", [], 2),
    ("parking_lot", "0.13.0", [], 2),
    ("rayon-core", "1.13.0", [], 2),
    ("rayon", "1.12.0", [], 2),
    # The published package's tests don't build (tokio-test pulls a second
    # tokio); the repo's workspace patches them to the path crate.
    ("tokio", "1.54.1", ["--features", "full,test-util"], 2,
     ("https://github.com/tokio-rs/tokio", "tokio-1.54.1")),
    ("toml", "1.1.8+spec-1.1.0", [], 2),
    # Tier 3: whole applications, cloned from the local checkouts at a
    # pinned commit (never the working tree: it may hold uncommitted
    # edits). Test commands follow each project's CI; `ver` is the commit.
    ("uiua", "637789911eae", ["--lib"], 3,
     (os.path.expanduser("~/code/uiua"), "637789911eae71316cd818fa81b25213724a437d", WS)),
    ("nushell", "4c175fa99ad9", ["--workspace", "--all-targets"], 3,
     (os.path.expanduser("~/code/nushell"), "4c175fa99ad90fc3f60b20c5935137fd17a1e7b5", WS)),
    ("rapier", "a306004de244", [], 3,
     (os.path.expanduser("~/code/rapier"), "a306004de2445e0f955b8568c62724ef2313f712", WS)),
    ("prql", "28bbf13c0482", ["-p", "prqlc", "-p", "prqlc-parser"], 3,
     (os.path.expanduser("~/code/prql"), "28bbf13c0482bd1acfa18211a1808822077c21f5", WS)),
    ("rune", "f67a45eac99e", ["--all-targets", "--all-features"], 3,
     (os.path.expanduser("~/code/rune"), "f67a45eac99ed609facc2b11d75352e556ffa0a0", WS)),
    # makepad's own tests live in its vendored libs and draw/platform crates
    # (not the ttf-parser/rustybuzz forks, whose test targets still name the
    # upstream crates, nor makepad-draw, whose lib tests are stale: none of
    # them build under stock either).
    ("makepad", "e72677c88036", ["-p", "makepad-zune-jpeg", "-p", "makepad-zune-png",
                                 "-p", "makepad-miniz", "-p", "makepad-vector",
                                 "-p", "makepad-live-compiler", "-p", "makepad-shader-compiler",
                                 "-p", "makepad-script-test"], 3,
     (os.path.expanduser("~/code/makepad-upstream"), "e72677c8803646971526bfc0caf0998c743d1efb", WS)),
    # Tier 4: the 2026-12-22 popular-crate roster (rayon, blake3, sha2 and
    # tokio are already in tiers 1-2). The repos at their release tags where
    # the published package lacks test data (zstd's C sources are a
    # submodule of its repo: clones recurse).
    ("ripgrep", "16.0.0", ["--workspace"], 4,
     ("https://github.com/BurntSushi/ripgrep", "16.0.0", WS)),
    ("zstd", "0.14.6", [], 4, ("https://github.com/gyscos/zstd-rs", "v0.14.6")),
    ("image", "0.25.10", [], 4, ("https://github.com/image-rs/image", "v0.25.10")),
    ("csv", "1.4.0", [], 4, ("https://github.com/BurntSushi/rust-csv", "1.4.0")),
    ("httparse", "1.10.1", [], 4, ("https://github.com/seanmonstar/httparse", "v1.10.1")),
    ("polars", "0.55.2", ["-p", "polars-core", "--lib", "--features", "object"], 4,
     ("https://github.com/pola-rs/polars", "rs-0.55.2", WS)),
]
# Per-side timeouts for the applications (seconds); the rest use --timeout.
TIMEOUTS = {"nushell": 7200, "rune": 5400, "makepad": 5400, "polars": 5400}

TEST_LINE = re.compile(r"^test (.+?) (?:- should panic )?\.\.\. (ok|FAILED|ignored)$")
RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed")
# A test binary killed by a signal prints no `FAILED` line for the test it
# was running (serde_json's SIGILL), only cargo's exit report.
CRASH = re.compile(r"process didn't exit successfully: .*\((signal: \d+[^)]*)\)")


def fetch_git(name, ver, url, tag, *_):
    d = os.path.join(OUT, "src", f"{name}-{ver}-git")
    if not os.path.exists(os.path.join(d, "Cargo.toml")):
        os.makedirs(os.path.dirname(d), exist_ok=True)
        if re.fullmatch(r"[0-9a-f]{40}", tag):
            # A commit (local checkout): clone, then detach at it.
            subprocess.run(["git", "clone", "-q", "--no-checkout", url, d], check=True)
            subprocess.run(["git", "-c", "advice.detachedHead=false", "-C", d, "checkout", "-q",
                            tag], check=True)
        else:
            subprocess.run(["git", "-c", "advice.detachedHead=false", "clone", "-q", "--depth",
                            "1", "--recurse-submodules", "--shallow-submodules", "--branch",
                            tag, url, d], check=True)
        # A single-crate repo has no workspace table: without one, cargo
        # adopts it into ours (it sits under our target/).
        manifest = os.path.join(d, "Cargo.toml")
        if not re.search(r"^(\[workspace\]|workspace\.)", open(manifest).read(), re.M):
            with open(manifest, "a") as f:
                f.write("\n[workspace]\n")
    return d


def fetch(name, ver):
    d = os.path.join(OUT, "src", f"{name}-{ver}")
    if os.path.exists(os.path.join(d, "Cargo.toml")):
        return d
    os.makedirs(os.path.dirname(d), exist_ok=True)
    url = f"https://static.crates.io/crates/{name}/{name}-{ver}.crate"
    req = urllib.request.Request(url, headers={"User-Agent": "pliron-crates-harness"})
    tgz = d + ".crate"
    with urllib.request.urlopen(req, timeout=60) as r, open(tgz, "wb") as f:
        f.write(r.read())
    with tarfile.open(tgz) as t:
        t.extractall(os.path.dirname(d), filter="data")
    os.remove(tgz)
    with open(os.path.join(d, "Cargo.toml"), "a") as f:
        f.write("\n[workspace]\n")
    return d


def dylib(profile):
    if os.name == "nt":
        return os.path.join(ROOT, "target", profile, "rustc_codegen_pliron.dll")
    ext = "dylib" if sys.platform == "darwin" else "so"
    return os.path.join(ROOT, "target", profile, f"librustc_codegen_pliron.{ext}")


def ws_wrapper(lib):
    """rustc wrapper that adds the backend to *workspace members only* (cargo's
    RUSTC_WORKSPACE_WRAPPER skips registry/git deps). `lib` is the keyed copy
    and the wrapper is named after its key (dylib contents + `PLIRON_*`), so
    cargo's fingerprint rebuilds just the members when the backend or a knob
    changes while the stock-built deps stay cached (`--deps stock`)."""
    h = os.path.basename(os.path.dirname(lib))
    w = os.path.join(OUT, f"wrap-{h}.sh")
    if not os.path.exists(w):
        os.makedirs(OUT, exist_ok=True)
        with open(w, "w") as f:
            f.write('#!/bin/sh\nrustc="$1"; shift\ncase " $* " in *" --crate-name "*) '
                    f'exec "$rustc" "$@" -Zcodegen-backend={lib};; esac\nexec "$rustc" "$@"\n')
        os.chmod(w, 0o755)
    return w


def run_tests(src, side, args, lib, jobs, timeout, release, deps_stock=False):
    tdir = os.path.join(OUT, f"target-{side}" + ("-ws" if deps_stock and side == "pliron" else ""))
    env = dict(os.environ)
    env["CARGO_INCREMENTAL"] = "0"
    env.pop("RUSTFLAGS", None)
    env.pop("RUSTDOCFLAGS", None)
    if deps_stock:
        # Stock-built deps must be native objects: a profile with `lto` makes stock
        # emit LLVM bitcode rlibs that the backend cannot link (prql's release
        # profile did exactly this). Both sides use the same profile override.
        env["CARGO_PROFILE_RELEASE_LTO"] = "off"
    if side == "pliron" and deps_stock:
        # Fast mode: only the crate's own code goes through the backend (deps and
        # doc-tests stay stock). Weaker than the full run, several times quicker.
        env["RUSTC_WORKSPACE_WRAPPER"] = ws_wrapper(lib)
        env["RUSTC_ICE"] = os.path.join(OUT, "ices")
        os.makedirs(env["RUSTC_ICE"], exist_ok=True)
    elif side == "pliron":
        flag = f"-Zcodegen-backend={lib.replace(os.sep, '/')}"
        env["RUSTFLAGS"] = flag
        env["RUSTDOCFLAGS"] = flag
        env["RUSTC_ICE"] = os.path.join(OUT, "ices")
        os.makedirs(env["RUSTC_ICE"], exist_ok=True)
    cmd = ["cargo", *PLUS_TC, "test", "--no-fail-fast", "--target-dir", tdir, "-j", str(jobs)]
    if release:
        cmd.append("--release")
    cmd += args
    t = time.time()
    try:
        p = subprocess.run(cmd, cwd=src, env=env, capture_output=True, text=True, timeout=timeout)
        log, rc = p.stdout + p.stderr, p.returncode
    except subprocess.TimeoutExpired as e:
        log = (e.stdout or b"").decode(errors="replace") + (e.stderr or b"").decode(errors="replace")
        rc = "timeout"
    res = {"rc": rc, "secs": round(time.time() - t, 1), "passed": 0, "failed": 0, "fails": [], "cmd": cmd}
    suite = ""
    for line in log.splitlines():
        if line.strip().startswith(("Running ", "Doc-tests ")):
            suite = line.strip().split(" (")[0]
        m = TEST_LINE.match(line)
        if m and m.group(2) == "FAILED":
            res["fails"].append(f"{suite} :: {m.group(1)}")
        m = CRASH.search(line)
        if m:
            res["fails"].append(f"{suite} :: <{m.group(1)}>")
        m = RESULT.match(line)
        if m:
            res["passed"] += int(m.group(1))
            res["failed"] += int(m.group(2))
    res["build_error"] = any(s in log for s in (
        "could not compile",
        "warning: build failed, waiting for other jobs to finish",
        "error: build failed",
    )) or (rc != 0 and rc != "timeout" and res["passed"] == 0 and res["failed"] == 0 and not res["fails"])
    res["ice"] = any(s in log for s in ("internal compiler error", "pipeline broke", "error: the compiler unexpectedly panicked"))
    res["fails"] = sorted(set(res["fails"]))
    return res, log


def stock_key(name, ver, args, release):
    """Cache key for a crate's stock-side result: it only depends on the crate
    source (name+version, or the pinned commit), cargo args, profile and the
    stock toolchain, never on the backend."""
    rv = subprocess.run(["rustc", *PLUS_TC, "-vV"], capture_output=True, text=True).stdout
    return hashlib.sha256(json.dumps([name, ver, args, release, rv, "lto-off-v1"]).encode()).hexdigest()[:20]


def stock_cached(key, fresh):
    """(res, log) from target/crates/stock-cache/<key>.json, or run `fresh()` and store it.
    A timed-out or build-error stock run is not cached."""
    path = os.path.join(OUT, "stock-cache", key + ".json")
    if not os.environ.get("PLIRON_CRATES_NOCACHE") and os.path.exists(path):
        d = json.load(open(path))
        d["res"]["cached"] = True
        return d["res"], d["log"]
    res, log = fresh()
    if res["rc"] != "timeout" and not res["build_error"]:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        json.dump({"res": res, "log": log}, open(path, "w"))
    return res, log


# r[impl verify.crates.pliron-only]
def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tier", type=int, default=1)
    ap.add_argument("--only-tier", type=int, default=0,
                    help="run only crates in exact tier N (does not overwrite report.json)")
    ap.add_argument("--only", default="")
    ap.add_argument("--debug", action="store_true", help="test profile instead of --release")
    ap.add_argument("--jobs", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=1800)
    # r[impl verify.crates.modes]
    ap.add_argument("--deps", choices=("pliron", "stock"), default="stock",
                    help="stock: build dependencies with stock rustc (cached across backend changes) "
                         "and only the workspace members with pliron; no doc-tests through pliron")
    ap.add_argument("--profile", default="release", help="backend dylib profile (release|debug)")
    ap.add_argument("--dylib", default="", help="explicit path to backend dylib (overrides --profile)")
    a = ap.parse_args()
    if a.only_tier:
        a.tier = a.only_tier
    only = set(filter(None, a.only.split(",")))
    lib = os.path.abspath(a.dylib) if a.dylib else dylib(a.profile)
    if not os.path.exists(lib):
        sys.exit(f"no backend dylib at {lib}: cargo build --{a.profile}")
    os.makedirs(os.path.join(OUT, "logs"), exist_ok=True)
    # From here on `lib` is the keyed copy: the flag (or the wrapper's name)
    # changes when the dylib or a code-affecting PLIRON_* variable does.
    lib = backend_path.backend_path(lib)
    if a.deps == "pliron":
        # Every unit there carries the flag: drop the ones of other backends
        # (what wiping the dir on a dylib change used to do).
        backend_path.gc(os.path.join(OUT, "target-pliron"), lib)
    rows = []
    for name, ver, args, tier, *git in CRATES:
        if (tier != a.only_tier if a.only_tier else tier > a.tier) or (only and name not in only):
            continue
        try:
            if git:
                src = fetch_git(name, ver, *git[0])
                if WS not in git[0][2:]:
                    args = ["-p", name] + args
            else:
                src = fetch(name, ver)
        except Exception as e:
            print(f"{name}: fetch failed: {e}")
            continue
        row = {"crate": f"{name}-{ver}"}
        os.utime(os.path.dirname(lib))  # in use: keyed copies are pruned by last use
        for side in ("stock", "pliron"):
            go = lambda: run_tests(src, side, args, lib, a.jobs, TIMEOUTS.get(name, a.timeout),
                                   not a.debug, a.deps == "stock")
            if side == "stock":
                r, log = stock_cached(stock_key(name, ver, args, not a.debug), go)
            else:
                r, log = go()
            open(os.path.join(OUT, "logs", f"{name}.{side}.log"), "w").write(log)
            row[side] = r
        only_p = sorted(set(row["pliron"]["fails"]) - set(row["stock"]["fails"]))
        row["pliron_only"] = only_p
        s, p = row["stock"], row["pliron"]
        status = (
            "ICE" if p["ice"] else
            "BUILD" if p["build_error"] and not s["build_error"] else
            "TIMEOUT" if p["rc"] == "timeout" and s["rc"] != "timeout" else
            "FAIL" if only_p or p["passed"] < s["passed"] or p["failed"] > s["failed"] else
            "skip" if s["build_error"] else
            # The stock baseline itself timed out (tokio under nightly-2026-10-22
            # stalled at 518/2310): pliron isn't worse, but the comparison is
            # partial — don't report it as a plain pass.
            "STOCKTO" if s["rc"] == "timeout" else "ok"
        )
        row["status"] = status
        rows.append(row)
        print(f"{status:8} {row['crate']:24} stock {s['passed']}/{s['failed']} ({s['secs']}s{' cached' if s.get('cached') else ''})  "
              f"pliron {p['passed']}/{p['failed']} ({p['secs']}s)  pliron-only {len(only_p)}", flush=True)
        for f in only_p[:10]:
            print(f"           {f}")
    bad = [r for r in rows if r["status"] in ("ICE", "BUILD", "FAIL", "TIMEOUT")]
    rev = subprocess.run([os.path.join(ROOT, "harness/src-rev.sh")], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    meta = {
        "tier": a.only_tier or a.tier,
        "exact_tier": bool(a.only_tier),
        "only": sorted(only),
        "deps": a.deps,
        "profile": a.profile,
        "debug": a.debug,
        "rev": rev,
        "when": int(time.time()),
        "count": len(rows),
        "bad": len(bad),
        "skipped": sum(r["status"] == "skip" for r in rows),
    }
    if not a.only_tier and not only:
        json.dump(rows, open(os.path.join(OUT, "report.json"), "w"), indent=1)
        json.dump(meta, open(os.path.join(OUT, "report-meta.json"), "w"), indent=1)
        json.dump({"meta": meta, "rows": rows}, open(os.path.join(OUT, f"report-tier{a.tier}.json"), "w"), indent=1)
    elif a.only_tier and not only:
        json.dump({"meta": meta, "rows": rows}, open(os.path.join(OUT, f"report-tier{a.only_tier}.json"), "w"), indent=1)
    elif not a.only_tier:
        # Preserve legacy report.json behavior for --only callers unless --only-tier is used.
        json.dump(rows, open(os.path.join(OUT, "report.json"), "w"), indent=1)
        json.dump(meta, open(os.path.join(OUT, "report-meta.json"), "w"), indent=1)
    rep_md = os.path.join(OUT, f"report-tier{a.only_tier}.md" if a.only_tier and not only else "report.md")
    with open(rep_md, "w") as f:
        f.write("| status | crate | stock pass/fail | pliron pass/fail | pliron-only |\n|---|---|---|---|---|\n")
        for r in rows:
            f.write(f"| {r['status']} | {r['crate']} | {r['stock']['passed']}/{r['stock']['failed']} | "
                    f"{r['pliron']['passed']}/{r['pliron']['failed']} | {', '.join(r['pliron_only'][:5])} |\n")
        f.write("\nRepro (pliron side): cd target/crates/src/<crate> && "
                f"RUSTFLAGS=-Zcodegen-backend={lib} RUSTDOCFLAGS=-Zcodegen-backend={lib} "
                f"cargo +{TOOLCHAIN} test --release --target-dir {os.path.join(OUT, 'target-pliron')}\n")
    print(f"\n{len(rows)} crates, {len(bad)} with pliron-only problems -> {rep_md}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
