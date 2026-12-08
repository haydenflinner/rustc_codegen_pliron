# big-vps remote build/test server

`big-vps` is the shared NixOS x86_64 Linux build server. Use it for gates,
correctness runs, and later long fuzz/compile-measurement lanes that are too
large for the local mac. It is shared infrastructure, not a dedicated runner:
other lanes may be serving vite and running headless Chromium at any time.

## Host layout

- SSH: `ssh big-vps` (non-interactive auth already configured on the mac)
- repo: `/persist/pliron/rustc_codegen_pliron`
- rustlantis: `/persist/pliron/rustlantis` (sibling layout expected by
  `harness/run.py`)
- persistent storage: `/persist`; use it for checkouts and large target dirs
- shared nix artifact cache: `/persist/cache` (used by other lanes too; do not
  reorganize or garbage-collect it unilaterally)

No system NixOS rebuild is required. Do not edit the host configuration or the
dsa lane's host files for ordinary pliron work.

## Toolchain: exact pinned nightly through Nix

The repo `flake.nix` is the reproducible environment. It uses the same
`nixpkgs` and `oxalica/rust-overlay` revisions as the dsa lane so store paths
and cache inputs are shared. rust-overlay carries the exact manifest for
`nightly-2026-10-22`; the aggregate toolchain contains:

- `rustc 1.101.0-nightly (1a2c4797e 2026-10-21)`
- `cargo 1.101.0-nightly`
- `rustc-dev` (the compiler rmeta/sysroot needed by `rustc_private`)
- `rust-src`
- `llvm-tools-preview`
- wasm targets `wasm32-unknown-unknown` and `wasm32-wasip1`

The shell also provides gcc/binutils, git, Python 3, Node.js, wabt, wasmtime,
binaryen, LLVM tools, cmake and pkg-config. A narrow rustup compatibility shim
supports the invocations used by this repo:

```sh
rustc +nightly-2026-10-22 --version
cargo +nightly-2026-10-22 --version
rustup target list --installed
rustup run nightly-2026-10-22 rustc --version
```

It deliberately rejects other toolchains. It is not a general rustup
installation and does not download new targets. In particular, the musl target
used by the manual `mold` stanza is not installed: rust-overlay treats
`rustc-dev` as a per-target extension, so adding `x86_64-unknown-linux-musl`
downloads a second large `rustc-dev` component. The default gate does not run
`mold`.

Generic glibc rustup binaries are not needed and are not part of this solution.

## First-time setup

```sh
ssh big-vps
mkdir -p /persist/pliron
cd /persist/pliron
git clone https://github.com/haydenflinner/rustc_codegen_pliron.git
cd rustc_codegen_pliron
git checkout bigvps-setup   # or main once merged

# Build and smoke-test the backend.
nix develop --command cargo build
nix develop --command sh -c '
  mkdir -p target/bigvps-smoke
  printf "fn main(){println!(\"bigvps-ok\");}\n" > target/bigvps-smoke/hello.rs
  rustc -O -Zcodegen-backend=$PWD/target/debug/librustc_codegen_pliron.so \
    target/bigvps-smoke/hello.rs -o target/bigvps-smoke/hello
  ./target/bigvps-smoke/hello
'
```

Expected output includes `bigvps-ok`.

For fuzz regression seeds, clone and build rustlantis as the repo sibling. Use
the pre-generic-`fma` revision: the pinned nightly knows `fmaf64`/`fmaf32`,
not the later generic `core::intrinsics::fma` spelling.

```sh
cd /persist/pliron
git clone https://github.com/cbeuw/rustlantis.git
cd rustlantis
git checkout dba16ba
cp config.toml.example config.toml
cd /persist/pliron/rustc_codegen_pliron
nix develop --command sh -c 'cd /persist/pliron/rustlantis && cargo build --release --bin generate'
```

## Running a gate from the mac

Push the branch first, then update the remote checkout and run the gate:

```sh
git push origin <branch>
ssh big-vps 'cd /persist/pliron/rustc_codegen_pliron &&
  git fetch origin &&
  git checkout <branch> &&
  git reset --hard origin/<branch> &&
  nix develop --command sh -c "PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/gate.py --jobs 2"'
```

`PLIRON_FUZZ_JOBS=2` matters: gate `--jobs` bounds the number of gate legs,
but the fuzz runner has its own default of up to eight compile workers.

Gate logs and the machine-readable summary stay on the server:

```sh
ssh big-vps 'cat /persist/pliron/rustc_codegen_pliron/target/gate/summary.json'
scp -r big-vps:/persist/pliron/rustc_codegen_pliron/target/gate ./target/gate-bigvps
```

On a fresh checkout, record the small smoke/std corpora once:

```sh
ssh big-vps 'cd /persist/pliron/rustc_codegen_pliron &&
  nix develop --command sh -c "nice -n 10 python3 harness/gate.py --jobs 2 --record"'
```

Subsequent gates do not need `--record` unless the corpora should be refreshed.
The larger `clcg` corpus is not recorded by default; record it explicitly with
`harness/corpus.sh clcg` if that coverage is wanted.

## x86_64-linux divergences

These are real host/toolchain divergences, not backend passes to fake:

- Many aarch64-only assembly-shape stanzas return early on x86_64. The x86_64
  assembly/ELF stanzas do run; the green x86_64 gate is not byte-for-byte the
  same coverage as the aarch64-mac gate.
- `AtomicI128`/`AtomicU128` are absent from stock std on x86_64-linux because
  the baseline target lacks `cmpxchg16b`. `test.sh` probes stock rustc and
  skips `atomic128` there.
- The direct-rustc `nostd` shape does not link even with stock rustc on
  x86_64-linux: the prebuilt core references Rust's internal unwind
  personality symbol through ELF DWARF metadata. `test.sh` probes stock rustc
  and skips the stanza when stock cannot link it.
- `floatminmax`'s checked-in zero-tie pin is aarch64 stock semantics. x86
  stock uses the second operand on a tie (`maxsd`/`minsd`); the stanza probes
  stock and skips on x86. Teaching pliron x86 tie-second semantics is a real
  backend parity TODO, not an environment issue.
- `pliron-clif-opt/tests/x64_loopft.rs` exposes a real x86_64-linux block
  placement divergence: the loop arm remains first even with
  `PLIRON_LOOPFT=0`. Those two tests are marked ignored only on
  x86_64-linux so the baseline gate can run while keeping the oracle visible
  (`--ignored` reproduces it).
- `/bin/echo` does not exist on NixOS. Tests must use `/bin/sh` or PATH lookup
  rather than assuming FHS paths.
- `lldb`, `mold`, `wild`, Docker and qemu are not installed. The debuginfo
  stanza still runs its backtrace/DWARF checks, but lldb variable-inspection
  legs are skipped. `sysroot`, `mold` and the full wasm sysroot `wasm` leg are
  outside the default gate as upstream designed.
- rustlantis output is generator-version-sensitive. Use the pinned
  `dba16ba` checkout described above; do not casually update it.
- rustlantis compile timeouts can be co-tenancy artifacts. The regression
  seed 3938 timeout observed here happened while machine load was above 35;
  the same seed passed when run uninterrupted. Treat a lone timeout under
  extreme load as infrastructure noise and rerun it before investigating the
  backend.

## Good-citizen rules

1. Never kill or starve other lanes. Check `ps`/`uptime` before disruptive
   work. The puffin lane's vite/node/chromium processes are legitimate load.
2. Run heavy commands under `nice -n 10`; use `--jobs 2` for routine gates.
   The default `--jobs 4` is for a quiet box.
3. Do not `nixos-rebuild switch` for pliron. The flake is additive and needs
   no machine-level change.
4. Nix store/cache writes can be large on first use. A `nix copy` process
   writing `/persist/cache` may be another lane or the post-build hook; do not
   kill it just because it is using CPU.
5. Keep large scratch data under `/persist/pliron` or the repo `target/`, not
   `/tmp` or the small root home.
6. Do not hide failures in expectations. If a failure is co-tenant noise,
   rerun and say so; if it is an arch/backend divergence, document it here or
   in the test/expectation that records it.

## Measured baseline

First cold setup on the shared box: backend dependency build about 5m47s;
gate build leg about 36s after that. The first `--jobs 2 --record` gate ran
155 jobs in 734s while the box also had puffin/vite/Chromium and nix-cache
load. The first fully green x86_64-linux gate ran 153 jobs in 676.1s at
`5e162fd8`, using `PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/gate.py
--jobs 2`; the fuzz regression leg was 485.8s of that total. Machine load
during the run was roughly 15-23 from co-tenants plus the gate itself, so
676s is a realistic shared-box warm-gate cost rather than a quiet-machine
lower bound. A standalone fuzz regression rerun with the same settings was
green in 418.9s.
