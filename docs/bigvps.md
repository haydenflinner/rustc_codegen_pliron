# big-vps remote build/test server

`big-vps` is the shared NixOS x86_64 Linux build server. Use it for gates,
correctness runs, and later long fuzz/compile-measurement lanes that are too
large for the local mac. It is shared infrastructure, not a dedicated runner:
other lanes may be serving vite and running headless Chromium at any time.

## Host layout

- SSH: `ssh big-vps` (non-interactive auth already configured on the mac)
- per-lane repos: `/root/pliron-<lane>` (for example `/root/pliron-bigvps`
  and `/root/pliron-fuzz`). Every lane owns exactly one mutable checkout;
  never run two gates or fuzz chains in the same checkout.
- legacy shared repo: `/persist/pliron/rustc_codegen_pliron`. This was the
  first proof-of-concept checkout and is now a reference, not a workspace.
- rustlantis: `/root/rustlantis`, pinned at `dba16ba`. This is shared as a
  read-only generator installation (the binary reads `config.toml` from its
  own root); a lane that needs to modify or rebuild rustlantis must copy it
  first. `harness/run.py` finds it as the sibling of `/root/pliron-<lane>`.
- persistent storage: `/persist`; large scratch may live there, but pliron
  working checkouts can use `/root` because both filesystems have ample space.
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
git clone https://github.com/haydenflinner/rustc_codegen_pliron.git /root/pliron-<lane>
cd /root/pliron-<lane>
git checkout main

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

For fuzz regression seeds, install rustlantis as `/root/rustlantis`, the
shared read-only generator sibling of the per-lane checkouts. Use the
pre-generic-`fma` revision: the pinned nightly knows `fmaf64`/`fmaf32`, not
the later generic `core::intrinsics::fma` spelling.

```sh
cd /root
git clone https://github.com/cbeuw/rustlantis.git
cd rustlantis
git checkout dba16ba
cp config.toml.example config.toml
cd /root/pliron-<lane>
nix develop --command sh -c 'cd /root/rustlantis && cargo build --release --bin generate'
```

Do not rebuild this shared installation after it exists. If a lane needs a
different rustlantis revision or patchset, copy `/root/rustlantis` into that
lane's own area and set `PLIRON_FUZZ_GENERATOR` to the copy's binary.

## Running a gate from the mac

Push the branch first, then update the remote checkout and run the gate:

```sh
git push origin <branch>
ssh big-vps 'cd /root/pliron-bigvps &&
  git fetch origin &&
  git checkout <branch> &&
  git reset --hard origin/<branch> &&
  flock /root/pliron-bigvps.gate.lock \
    nix develop --command sh -c "PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/gate.py --jobs 2"'
```

Substitute the lane's own checkout and lock path for `/root/pliron-bigvps`.
The lock serializes accidental duplicate invocations within one lane; it is
not a substitute for giving each lane its own checkout.

`PLIRON_FUZZ_JOBS=2` matters: gate `--jobs` bounds the number of gate legs,
but the fuzz runner has its own default of up to eight compile workers.

Gate logs and the machine-readable summary stay on the server:

```sh
ssh big-vps 'cat /root/pliron-bigvps/target/gate/summary.json'
scp -r big-vps:/root/pliron-bigvps/target/gate ./target/gate-bigvps
```

On a fresh checkout, record the small smoke/std corpora once:

```sh
ssh big-vps 'cd /root/pliron-bigvps &&
  flock /root/pliron-bigvps.gate.lock \
    nix develop --command sh -c "PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/gate.py --jobs 2 --record"'
```

Subsequent gates do not need `--record` unless the corpora should be refreshed.
The larger `clcg` corpus is not recorded by default; record it explicitly with
`harness/corpus.sh clcg` if that coverage is wanted.

## Shared-host workflow frictions

The first validation attempt proved why checkout sharing is disallowed: two
ssh-driven gates overlapped for about a minute in
`/persist/pliron/rustc_codegen_pliron`. The second run recreated
`target/gate`, deleting the first run's `unit.log`; the first then recorded a
false-looking unit failure whose log could not even be inspected. Treat any
result from that shared checkout during the transition as a smoke signal only.
A validation of record must be a clean run in the lane's own `/root/pliron-*`
checkout, started after no other gate or fuzz runner is using that checkout.

Per-lane checkouts trade bootstrap cost for isolation: a cold backend build is
about 6 minutes on a quiet box and took 12m53s in the clean fuzz-lane checkout
while co-tenant load was mostly in the high 20s and 30s, and a long-lived
target directory can grow to tens of GiB. Disk is ample; CPU-time and memory
bandwidth are the real cost. Do not copy the proof-of-concept checkout's
37GiB target directory as a shortcut.

The fuzzchain memory/swap backstop in `harness/memguard.py` reads macOS
`memory_pressure`/`sysctl vm.swapusage` on the mac and Linux `/proc/meminfo`
on big-vps. Linux memory pressure is `MemAvailable / MemTotal`; zero total
swap means there is no swap constraint, not artificial pressure. Run chains
with `--min-memfree 10` there so they stand down before a co-tenant workload
or the chains themselves push the host toward the OOM killer.

## syn inputs for repartition/COSTHOMES validation

There are two distinct syn inputs; do not conflate them:

1. `/root/syn` is a full git checkout of `dtolnay/syn` at tag `2.0.119`
   (commit `3295f9e9841785ac88a5e558c884854d5fb7d67f`). Unlike the
   crates.io registry copy, it contains `tests/features`, the unpublished
   `syn-test-suite` dev-dependency, so Cargo dependency resolution succeeds.
   Its large rust-lang/rust parser corpus is materialized at
   `/root/syn/tests/rust` at commit
   `77cf889bc178ddb44d6a1c78e5a820b5abb31d8d` (416 MiB unpacked). Treat
   `/root/syn` as a shared read-only input checkout.
2. `harness/ctime.py`'s `syn` input is the registry source under
   `/root/.cargo/registry/src/*/syn-2.*` plus direct-rustc builds of only
   `proc-macro2`, `quote` and `unicode-ident`, with syn's default
   features plus `full` passed as direct `--cfg feature="..."` arguments. It
   deliberately bypasses Cargo, so it does not need `syn-test-suite` or
   `tests/rust`. The repartition branch's `harness/repart_inputs.py` reuses
   this input shape.

First-time input setup, once per host:

```sh
ssh big-vps '
  git clone https://github.com/dtolnay/syn.git /root/syn
  cd /root/syn
  git checkout 2.0.119

  rev=77cf889bc178ddb44d6a1c78e5a820b5abb31d8d
  mkdir -p tests/rust
  curl -L --retry 3 -o /root/syn-rust-tests.tar.gz \
    "https://github.com/rust-lang/rust/archive/$rev.tar.gz"
  tar -xzf /root/syn-rust-tests.tar.gz --strip-components=1 -C tests/rust
  printf "%s\n" "$rev" > tests/rust/COMMIT
  rm /root/syn-rust-tests.tar.gz
'
```

Then populate Cargo's cache through the pinned shell. `cargo fetch` resolves
the full workspace, including dev-dependencies, even though a plain build
compiles only syn's normal dependencies:

```sh
ssh big-vps 'cd /root/pliron-<lane> &&
  nix develop --command sh -c "cd /root/syn && cargo fetch"'
```

A Cargo/offline proof that the full checkout itself builds through pliron is:

```sh
ssh big-vps 'cd /root/pliron-<lane> &&
  nix develop --command sh -c "
    nice -n 10 cargo build -p rustc_codegen_pliron &&
    BE=$(python3 harness/backend_path.py) &&
    cd /root/syn &&
    CARGO_TARGET_DIR=/root/pliron-<lane>/target/syn-cargo-proof \
    RUSTC_WRAPPER= \
    RUSTFLAGS=\"-Zcodegen-backend=$BE -C codegen-units=8\" \
    nice -n 10 cargo build -q --release --offline --features full
  "'
```

The output rlib is `/root/pliron-<lane>/target/syn-cargo-proof/release/libsyn.rlib`.
Use a target directory inside the lane checkout, not a shared `/root/syn-target*`,
when more than one lane may run the proof.

Proven on 2026-12-08 at pliron `cedd5f7c`: the Cargo/offline build of
`/root/syn` through a debug pliron backend produced a 4.8 MiB
`libsyn.rlib`, and the direct `ctime.py` input produced a 7,671,858-byte
`libsyn.rlib`. The cold lane backend build took 13m52s while co-tenant load
was around 50; the syn compiles themselves are small compared with that
bootstrap cost.

A smaller smoke that uses exactly `harness/ctime.py`'s direct-rustc syn input
is:

```sh
ssh big-vps 'cd /root/pliron-<lane> &&
  nix develop --command sh -c "nice -n 10 python3 harness/ctime.py --only syn --runs 1 --debug-dylib"'
```

On the repartition branch, the COSTHOMES validation itself is expected to be
driven from that lane's own checkout with the direct input harness:

```sh
ssh big-vps 'cd /root/pliron-repart &&
  flock /root/pliron-repart.repart.lock \
    nix develop --command sh -c "nice -n 10 python3 harness/repart_inputs.py \
      --input syn --modes identity,on --codegen-units 8 --prefix target/repart-cost-syn \
      --env identity:PLIRON_REPART_COSTHOMES=1 \
      --env on:PLIRON_REPART_COSTHOMES=1"'
```

That last command is the lane handoff recipe, not something every lane should
run: `repart_inputs.py` lives on the repartition branch and the repartition
lane owns `/root/pliron-repart`. The build writes one output tree per mode as
`target/repart-cost-syn-identity` and `target/repart-cost-syn-on`, with rustc
logs beside them as `target/repart-cost-syn-<mode>-build.log`.

## Running fuzz chains

Fuzz chains belong in the fuzz lane's own checkout, normally
`/root/pliron-fuzz`. Keep them niced, bounded to two compile workers, and
memory-guarded. The fleet launcher starts the updater, the native and eqedge
rustlantis chains, the wasm chain, and rafuzz, each with its own lock and log:

```sh
ssh big-vps 'cd /root/pliron-fuzz && bash harness/fuzzfleet.sh start'
```

Do not start a second fleet in the same checkout. `flock -n` makes duplicate
services fail into their own log rather than queue behind the live one. Chain
state, copied results, backend snapshots, service PID files and failure
artifacts remain under `/root/pliron-fuzz/target/fuzzchain/`; rafuzz state is
under `target/rafuzz/`. Inspect the fleet with:

```sh
ssh big-vps 'cd /root/pliron-fuzz && bash harness/fuzzfleet.sh status'
```

`harness/fuzzupdate.py` is the update discipline. It polls `origin/main`,
takes `target/fuzzchain/batch.lock` exclusively so rustlantis/wasm batches are
not running, fast-forwards the checkout, rebuilds `rustc_codegen_pliron` and
`clif-check`, and records `target/fuzzchain/updater.json`. The chains snapshot
the backend only inside the shared batch lock; when they see the new HEAD at a
boundary they exit 75 and `harness/fuzzservice.sh` restarts them with the new
harness. rafuzz uses snapshotted binaries, drains its small running jobs, then
restarts the same way.

The chains stop on the first failing batch. Use a new label rather than
mutating an old chain's state file when intentionally restarting coverage.
Treat rustlantis compile timeouts under extreme co-tenant load as noise until
rerun, per the divergence notes below, but do not erase or restart a state
marked `failed` without triaging it.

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
  the same seed passed when run uninterrupted. During the first per-lane
  validation, load reached the 60-78 range and individual niced rustc
  processes received only about 20% of a CPU, so a 300s wall-clock compile
  timeout was only about 60 CPU-seconds of work. Treat a lone timeout under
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
5. Keep large scratch data under the lane checkout's `target/` or `/persist`,
   not `/tmp`. `/root/pliron-*` checkouts are themselves fine: the root
   filesystem has ample space.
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

The first clean per-lane validation of a real migration branch ran in
`/root/pliron-fuzz` at `4a9c164f` with `PLIRON_FUZZ_JOBS=2 nice -n 10
python3 harness/gate.py --full --jobs 2 --record`: 156/156 jobs passed in
3378.2s (56.3 minutes) while other lanes drove load into the 60-78 range.
That wall-time includes a cold 773.3s build, cold 753.1s unit-test binary
compilation/execution, corpus recording, the full wasm sysroot leg (1198.6s)
and fuzz regression (1492.9s). Treat it as proof of correctness under extreme
co-tenancy, not as the steady-state gate cost: a warm default gate remains
about 11 minutes, and a warm `--full` gate should be substantially cheaper
than this cold first run.
