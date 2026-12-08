#!/usr/bin/env bash
# Start or inspect the big-vps fuzz fleet from the lane checkout.
# Services restart themselves only for checkout-update exit 75; a failing
# chain stays down so its artifacts remain the signal.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD
OUT=$ROOT/target/fuzzchain
mkdir -p "$OUT" "$ROOT/target/rafuzz"

start_service() {
  local label=$1; shift
  local log=$OUT/$label.log
  nohup flock -n "$OUT/$label.lock" \
    nix develop --command bash harness/fuzzservice.sh "$label" -- "$@" \
    >> "$log" 2>&1 < /dev/null &
  echo "started $label launcher pid $! (log $log)"
}

case "${1:-start}" in
  start)
    shift || true
    start_service updater nice -n 10 python3 harness/fuzzupdate.py --interval 900
    start_service native env PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/fuzzchain.py rustlantis \
      --label native --start 201906 --jobs 2 --max-load 64 --min-memfree 10
    start_service eqedge env PLIRON_FUZZ_JOBS=2 nice -n 10 python3 harness/fuzzchain.py rustlantis \
      --label eqedge --start 301194 --jobs 2 --max-load 64 --min-memfree 10
    start_service wasm nice -n 10 python3 harness/fuzzchain.py wasm \
      --label wasm --start 585 --batch 20 --max-load 64 --min-memfree 10
    start_service rafuzz env RAFUZZ_CLIF_JOBS=2 nice -n 10 python3 harness/rafuzz.py loop \
      --jobs 2 --max-load 64 --min-memfree 10 --clif-check target/debug/clif-check
    ;;
  status)
    nix develop --command python3 harness/fuzzstatus.py
    ;;
  *)
    echo "usage: harness/fuzzfleet.sh [start|status]" >&2
    exit 2
    ;;
esac
