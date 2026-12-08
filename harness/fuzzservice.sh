#!/usr/bin/env bash
# fuzzservice.sh LABEL -- COMMAND [ARGS...]
# Run COMMAND as a persistent fuzz service. Exit 75 (fuzzchain's update
# restart code) restarts the command; any other status exits the service.
set -u
cd "$(dirname "$0")/.."
label=${1:?usage: fuzzservice.sh LABEL -- COMMAND [ARGS...]}
shift
[ "${1:-}" = "--" ] && shift
[ $# -gt 0 ] || { echo "fuzzservice: missing command" >&2; exit 2; }
pidfile="target/fuzzchain/service-$label.pid"
mkdir -p target/fuzzchain
echo $$ > "$pidfile"
trap 'rm -f "$pidfile"' EXIT
while :; do
  echo "[$(date +%H:%M:%S)] service $label: start $*"
  "$@"
  rc=$?
  echo "[$(date +%H:%M:%S)] service $label: exit rc=$rc"
  if [ "$rc" -ne 75 ]; then
    exit "$rc"
  fi
  echo "[$(date +%H:%M:%S)] service $label: restarting after checkout update"
  sleep 5
done
