#!/usr/bin/env bash
# harness/linux-docker.sh — build and test the backend on Linux x86-64 from a
# macOS host, in docker (OrbStack; x86_64 runs under Rosetta emulation).
#
#   harness/linux-docker.sh up                create+start the persistent container (first use:
#                                             also builds the image, ~10 min one-off)
#   harness/linux-docker.sh build [ARGS]      cargo build the backend (dev profile)
#   harness/linux-docker.sh build-release     cargo build --release (perf measurements)
#   harness/linux-docker.sh runtest FILE.rs   compile+run FILE with stock rustc AND with
#                                             the pliron backend, diff the outputs
#   harness/linux-docker.sh testsh [ARGS]     ./test.sh inside the container (TEST_NOBUILD=1)
#   harness/linux-docker.sh gate [ARGS]       harness/gate.py inside the container
#   harness/linux-docker.sh kbench [FILTER]   kernel ns/op A/B, llvm vs pliron (both emulated)
#   harness/linux-docker.sh shell             interactive shell in the container
#   harness/linux-docker.sh exec CMD...       any command in the container
#   harness/linux-docker.sh down              remove the container (volumes/artifacts stay)
#   harness/linux-docker.sh clean             down + remove the target volume (fresh rebuild)
#   harness/linux-docker.sh status            container/image/volume state
#   harness/linux-docker.sh jobs              list job logs;  joblog [NAME]  print one
#
# Layout: one PERSISTENT container `pliron-linux-x64` (so a build survives the
# macOS-side client disconnecting — `docker run --rm` builds died with the
# client). The repo is bind-mounted at /src (writes inside the container land
# on the macOS checkout, owned by the host user — OrbStack maps ownership).
# The repo's target/ is SHADOWED by the docker volume `pliron-linux-target`,
# so every path scripts hardcode ($PWD/target/debug/librustc_codegen_pliron.so,
# target/tests, target/gate, ...) is Linux-only and never touches the macOS
# target dir. The crates.io registry cache is the volume `pliron-linux-cargo`.
#
# Everything in the container is x86_64 emulated by Rosetta: rustc, cargo and
# the test binaries. Roughly 3-5x native-x86 compile times (measured: rustc
# -O hello-world 1.5-2 s CPU vs ~0.4 s native); see target/linux-bringup-report.md
# (host side) for numbers.
#
# CARGO_BUILD_JOBS inside the container defaults to 4 (the VM is capped at
# ~8 GB; several O3 rustc instances at once is what earlyoom kills).
# Override with JOBS=N in the environment. Pass extra env to the container
# with ENV_VARS="A=B C=D".
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD

IMAGE=pliron-linux-x64
CTR=pliron-linux-x64
VOL_TARGET=pliron-linux-target
VOL_CARGO=pliron-linux-cargo
JOBS=${JOBS:-4}

if ! docker info >/dev/null 2>&1; then
  echo "linux-docker: docker is not up — start OrbStack first:  orbctl start" >&2
  exit 1
fi

ensure_image() {
  if docker image inspect "$IMAGE" >/dev/null 2>&1; then return; fi
  echo "linux-docker: building image $IMAGE (rustup + pinned nightly, one-off)..." >&2
  docker build --platform linux/amd64 -t "$IMAGE" - <<'EOF'
FROM --platform=linux/amd64 debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    curl ca-certificates gcc g++ binutils git python3 procps xz-utils file time nodejs \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup.sh \
    && sh /tmp/rustup.sh -y --default-toolchain none --profile minimal \
    && rm /tmp/rustup.sh
RUN rustup toolchain install nightly-2026-10-22 --profile minimal \
    --component rustc-dev,rust-src,llvm-tools-preview \
    && rustup default nightly-2026-10-22 \
    && rustup target add wasm32-unknown-unknown
RUN rustc --version && rustc --print target-list | grep -x x86_64-unknown-linux-gnu
EOF
}

up() {
  ensure_image
  if docker ps --format '{{.Names}}' | grep -qx "$CTR"; then return; fi
  if docker ps -a --format '{{.Names}}' | grep -qx "$CTR"; then
    docker start "$CTR" >/dev/null; return
  fi
  docker create --name "$CTR" --platform linux/amd64 \
    -v "$ROOT:/src" \
    -v "$VOL_TARGET:/src/target" \
    -v "$VOL_CARGO:/opt/cargo/registry" \
    -w /src \
    -e CARGO_BUILD_JOBS="$JOBS" \
    -e RUSTC_ICE=/src/target/ices \
    "$IMAGE" sleep infinity >/dev/null
  docker start "$CTR" >/dev/null
  echo "linux-docker: container $CTR up (jobs=$JOBS)" >&2
}

xec() {
  local ttyflags=()
  [ -t 0 ] && [ -t 1 ] && ttyflags=(-it)
  local envargs=()
  for kv in ${ENV_VARS:-}; do envargs+=( -e "$kv" ); done
  docker exec "${ttyflags[@]}" "${envargs[@]}" "$CTR" "$@"
}


# --- detached jobs -----------------------------------------------------------
# Long jobs (build, testsh, gate) run through `docker exec -d`: the daemon
# owns the process, so the job survives ANY macOS-side disconnect (a plain
# `docker run --rm` build died at 5 min when its client connection dropped).
# State: /src/target/linux-jobs/<name>.{log,rc} in the target volume.
# If the host-side script dies mid-wait, re-invoke the same command: a running
# job is detected by a fresh log with no .rc and re-attached, not restarted.
job_start() {
  local name=$1; shift
  xec mkdir -p /src/target/linux-jobs
  if [ -z "$(xec sh -c "rm -f /src/target/linux-jobs/$name.rc; echo done" 2>/dev/null)" ]; then
    echo "linux-docker: container not responding" >&2; exit 1
  fi
  docker exec -d "$CTR" sh -c "( $* ) > /src/target/linux-jobs/$name.log 2>&1; echo \$? > /src/target/linux-jobs/$name.rc"
}
# Stream a running/finished job's log and wait for completion. Prints new
# lines as they appear; returns the job's exit code.
job_wait() {
  local name=$1 seen=0 n rc
  while :; do
    n=$( (xec sh -c "wc -l < /src/target/linux-jobs/$name.log 2>/dev/null || echo 0" 2>/dev/null || echo 0) | tr -d ' \r')
    n=${n:-0}
    if [ "$n" -gt "$seen" ] 2>/dev/null; then
      (xec sh -c "sed -n '$((seen+1)),${n}p' /src/target/linux-jobs/$name.log" 2>/dev/null || true)
      seen=$n
    fi
    rc=$( (xec sh -c "cat /src/target/linux-jobs/$name.rc 2>/dev/null || true" 2>/dev/null || true) | tr -d ' \r')
    [ -n "$rc" ] && return "$rc"
    sleep 4
  done
}
job_run() {  # job_run NAME CMD... — start (or note already-started) and wait
  local name=$1; shift
  if xec test -e "/src/target/linux-jobs/$name.log" 2>/dev/null      && ! xec test -e "/src/target/linux-jobs/$name.rc" 2>/dev/null; then
    echo "linux-docker: job '$name' has a log and no .rc — either still running from an"
    echo "earlier invocation (re-attaching) or a dead remnant. If it is stuck:"
    echo "  ./harness/linux-docker.sh exec rm -f /src/target/linux-jobs/$name.log" >&2
  else
    job_start "$name" "$@"
  fi
  job_wait "$name"
}

cmd=${1:-help}
case "$cmd" in
  up) up ;;
  down)
    docker rm -f "$CTR" >/dev/null 2>&1 && echo "linux-docker: container removed (volumes kept)" || echo "linux-docker: no container" ;;
  clean)
    docker rm -f "$CTR" >/dev/null 2>&1 || true
    docker volume rm -f "$VOL_TARGET" >/dev/null 2>&1 || true
    echo "linux-docker: dropped container + $VOL_TARGET (next build is from scratch)" ;;
  status)
    echo "-- image:";     docker image inspect "$IMAGE" --format '  {{.Id}} {{.Size}} bytes' 2>/dev/null || echo "  (not built)"
    echo "-- container:"; docker ps -a --filter "name=^/$CTR\$" --format '  {{.Status}}' 2>/dev/null || true
    echo "-- volumes:";   docker volume ls --format '{{.Name}}' | grep pliron-linux | sed 's/^/  /' || echo "  (none)"
    docker exec "$CTR" df -h /src/target 2>/dev/null | tail -1 | sed 's/^/  target volume: /' || true ;;
  shell)
    up; xec bash -l ;;
  exec)
    shift; up; xec "$@" ;;
  build)
    shift; up; job_run build cargo build "$@" ;;
  build-release)
    shift; up; job_run build-release cargo build --release "$@" ;;
  runtest)
    f=${2:?usage: linux-docker.sh runtest FILE.rs}; up
    # A host path outside the repo is invisible in the container (/src/target is
    # the Linux volume!): copy it in. Paths already under the repo work as-is.
    case "$f" in
      /src/*|tests/*|bench/*) ;;
      *) if [ -f "$f" ]; then
           docker cp "$f" "$CTR:/tmp/runtest-input.rs" >/dev/null
           f=/tmp/runtest-input.rs
         elif [ -f "$ROOT/$f" ]; then
           docker cp "$ROOT/$f" "$CTR:/tmp/runtest-input.rs" >/dev/null
           f=/tmp/runtest-input.rs
         fi ;;
    esac
    xec sh -c '
      set -e
      f="'"$f"'"
      mkdir -p /tmp/rt
      echo "== stock llvm rustc =="
      if rustc -O --edition 2024 "$f" -o /tmp/rt/llvm-bin; then
        /tmp/rt/llvm-bin > /tmp/rt/llvm.raw 2>&1; echo "exit: $?" >> /tmp/rt/llvm.raw
        sed -E "s/\(([0-9]+)\) panicked/panicked/" /tmp/rt/llvm.raw > /tmp/rt/llvm.out
      else
        echo "LLVM COMPILE FAILED" > /tmp/rt/llvm.out
      fi
      cat /tmp/rt/llvm.out
      echo "== pliron backend =="
      if rustc -O --edition 2024 -Zcodegen-backend=/src/target/debug/librustc_codegen_pliron.so "$f" -o /tmp/rt/pliron-bin; then
        /tmp/rt/pliron-bin > /tmp/rt/pliron.raw 2>&1; echo "exit: $?" >> /tmp/rt/pliron.raw
        sed -E "s/\(([0-9]+)\) panicked/panicked/" /tmp/rt/pliron.raw > /tmp/rt/pliron.out
      else
        echo "PLIRON COMPILE FAILED" > /tmp/rt/pliron.out
      fi
      cat /tmp/rt/pliron.out
      if diff -u /tmp/rt/llvm.out /tmp/rt/pliron.out; then
        echo "MATCH: outputs identical"
      else
        echo "MISMATCH: outputs differ"; exit 1
      fi' ;;
  testsh)
    shift; up
    job_run testsh env TEST_NOBUILD=1 ./test.sh "$@" ;;
  gate)
    shift; up; job_run gate python3 harness/gate.py "$@" ;;
  joblog)
    up; xec cat "/src/target/linux-jobs/${2:-build}.log" ;;
  jobs)
    up; xec ls -la /src/target/linux-jobs/ 2>/dev/null || echo "(no jobs yet)" ;;
  kbench)
    # kernel A/B: build the kernels bench with stock rustc and the backend
    # (cargo-cached after the first time), run COUNT epochs of FILTER under
    # both, print side by side. Both binaries are equally Rosetta-emulated, so
    # relative ns/op deltas still reflect generated-code quality. For noise
    # isolation use COUNT=3+ and an idle VM (a running gate/testsh skews it).
    shift; up
    filt=${1:-}
    echo "kbench: building both sides (cargo-cached)..." >&2
    xec sh -c 'cd /src && cargo rustc -p pliron-bench --bench kernels --profile bench \
        --message-format json-render-diagnostics 2>/dev/null | \
        python3 -c "import json,sys
ex=None
for line in sys.stdin:
    try: m=json.loads(line)
    except ValueError: continue
    if m.get(\"reason\")==\"compiler-artifact\" and m.get(\"executable\"): ex=m[\"executable\"]
print(ex or \"\")" > /tmp/kb-llvm.exe' || { echo "kbench: llvm build failed" >&2; exit 1; }
    xec sh -c 'cd /src && cargo rustc -p pliron-bench --bench kernels --profile bench \
        --message-format json-render-diagnostics -- -Zcodegen-backend=/src/target/debug/librustc_codegen_pliron.so 2>/dev/null | \
        python3 -c "import json,sys
ex=None
for line in sys.stdin:
    try: m=json.loads(line)
    except ValueError: continue
    if m.get(\"reason\")==\"compiler-artifact\" and m.get(\"executable\"): ex=m[\"executable\"]
print(ex or \"\")" > /tmp/kb-pliron.exe' || { echo "kbench: pliron build failed" >&2; exit 1; }
    llvm_exe=$(xec cat /tmp/kb-llvm.exe | tr -d '\r'); pliron_exe=$(xec cat /tmp/kb-pliron.exe | tr -d '\r')
    [ -n "$llvm_exe" ] && [ -n "$pliron_exe" ] || { echo "kbench: no executable in cargo output" >&2; exit 1; }
    bt=${BENCHTIME:-0.3s}; ct=${COUNT:-1}
    xec "$llvm_exe" -benchtime "$bt" -count "$ct" -cpu 1 -benchmem $filt > /tmp/kb-llvm.txt
    xec "$pliron_exe" -benchtime "$bt" -count "$ct" -cpu 1 -benchmem $filt > /tmp/kb-pliron.txt
    python3 - /tmp/kb-llvm.txt /tmp/kb-pliron.txt <<'PYEOF'
import sys
def rows(p):
    out = {}
    for line in open(p):
        f = line.split()
        if len(f) >= 4 and f[0].startswith("Benchmark"):
            out[f[0][len("Benchmark"):].rsplit("-", 1)[0]] = float(f[2])
    return out
lv, pl = rows(sys.argv[1]), rows(sys.argv[2])
for k in sorted(set(lv) | set(pl)):
    if k in lv and k in pl:
        print(f"{k:<28} llvm {lv[k]:>14.0f} ns/op   pliron {pl[k]:>14.0f} ns/op   x{pl[k]/lv[k]:.3f}")
    else:
        print(f"{k:<28} (missing on one side)")
print("(ratios under uniform Rosetta emulation; emulation compresses real deltas)")
PYEOF
 ;;
  help|*)
    sed -n '3,22p' "$0" ;;
esac
