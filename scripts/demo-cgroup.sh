#!/usr/bin/env bash
# Exercise mvmeter-agent against real cgroup v2 without Firecracker or KVM.
# Each "sandbox" is a busy loop placed in its own child cgroup, the same
# shape the Firecracker jailer creates. Needs root (to write cgroup.procs).
set -euo pipefail

ROOT=${CGROUP_ROOT:-/sys/fs/cgroup/mvmeter-demo}
LEDGER=${LEDGER:-$(mktemp -t mvmeter-demo.XXXX.jsonl)}
# BIN: directory holding mvmeter and mvmeter-agent (e.g. ~/.cargo/bin after
# `cargo install`). Unset, the script builds the checkout and uses target/debug.
BIN=${BIN:-}

IDS=$(mktemp -d)
for i in 1 2 3 4; do
  echo "{\"tenant\":\"demo\",\"session\":\"sess-$(( (i + 1) / 2 ))\",\"task\":\"task-$i\",\"vcpus\":1,\"mem_mib\":256}" > "$IDS/demo-$i.json"
done

if [ -z "$BIN" ]; then
  cargo build -q
  BIN=target/debug
fi
mkdir -p "$ROOT"
"$BIN/mvmeter-agent" --cgroup-root "$ROOT" --ledger "$LEDGER" --identity-dir "$IDS" &
AGENT=$!
trap 'kill $AGENT 2>/dev/null || true; rmdir "$ROOT"/demo-* "$ROOT" 2>/dev/null || true' EXIT
sleep 0.5

for i in 1 2 3; do
  mkdir "$ROOT/demo-$i"
  ( echo $BASHPID > "$ROOT/demo-$i/cgroup.procs"; exec timeout "0.$((i * 3))" sh -c 'while :; do :; done' ) || true
done
# Shorter than any scrape interval:
mkdir "$ROOT/demo-4"
( echo $BASHPID > "$ROOT/demo-4/cgroup.procs"; exec true )

sleep 0.5
"$BIN/mvmeter" --ledger "$LEDGER" intervals
echo
"$BIN/mvmeter" --ledger "$LEDGER" cost --by session
echo "ledger: $LEDGER"
