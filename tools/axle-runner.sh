#!/usr/bin/env bash
# Headless macOS VM gate runner (`tart`) for Axle (Phase 5).
# Runs the exact signed Axle binary inside an isolated macOS guest without touching Host focus,
# mouse, or clipboard. Exit codes: 0 = PASS, 1 = FAIL, 2 = INVALID.
#
# Usage:
#   tools/axle-runner.sh --vm <name> [--ssh-user admin] [--repo-path ~/axle] [--m4] [--dry-run]
set -euo pipefail

VM_NAME="${AXLE_TART_VM:-axle-macos-gate}"
SSH_USER="${AXLE_TART_USER:-admin}"
GUEST_REPO="${AXLE_TART_REPO:-axle}"
EXTRA_GATES=()
DRY_RUN=0

while [ $# -gt 0 ]; do
  case "$1" in
    --vm) VM_NAME="$2"; shift 2 ;;
    --ssh-user) SSH_USER="$2"; shift 2 ;;
    --repo-path) GUEST_REPO="$2"; shift 2 ;;
    --m4|--studio) EXTRA_GATES+=("$1"); shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) sed -n '2,9p' "$0"; exit 0 ;;
    *) echo "INVALID: unknown option $1" >&2; exit 2 ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HOST_AGENT="${AXLE_APP:-$HOME/Applications/Axle.app}/Contents/MacOS/axle-agent"
TART_ARGS=(run --no-graphics --no-clipboard --no-usb-accessories "$VM_NAME")

if [ "$DRY_RUN" -eq 1 ]; then
  echo "DRY-RUN: tart ${TART_ARGS[*]}"
  echo "DRY-RUN: host_agent=$HOST_AGENT ssh_user=$SSH_USER guest_repo=$GUEST_REPO"
  exit 0
fi

if ! command -v tart >/dev/null 2>&1; then
  echo "INVALID: tart_not_installed (install with: brew install cirruslabs/cli/tart)" >&2
  exit 2
fi

if ! tart list --quiet | grep -qxF "$VM_NAME"; then
  echo "INVALID: vm_not_found ($VM_NAME)" >&2
  exit 2
fi

if [ ! -x "$HOST_AGENT" ]; then
  echo "INVALID: host_signed_agent_missing ($HOST_AGENT; run tools/build-app.sh first)" >&2
  exit 2
fi

HOST_SHA="$(shasum -a 256 "$HOST_AGENT" | awk '{print $1}')"
TART_PID=""
cleanup() {
  if [ -n "$TART_PID" ]; then
    tart stop "$VM_NAME" >/dev/null 2>&1 || true
    kill "$TART_PID" >/dev/null 2>&1 || true
    wait "$TART_PID" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

tart "${TART_ARGS[@]}" >/tmp/axle-tart-runner.log 2>&1 &
TART_PID=$!

VM_IP=""
for _ in $(seq 1 45); do
  VM_IP="$(tart ip "$VM_NAME" 2>/dev/null || true)"
  [ -n "$VM_IP" ] && break
  sleep 1
done
if [ -z "$VM_IP" ]; then
  echo "INVALID: ssh_unreachable (could not obtain guest IP for $VM_NAME)" >&2
  exit 2
fi

SSH_OPTS=(-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 -o BatchMode=yes)
ssh_guest() { ssh "${SSH_OPTS[@]}" "${SSH_USER}@${VM_IP}" "$@"; }

# Preflight inside guest: verify doctor, grants, socket, and exact binary SHA-256 parity.
GUEST_SHA="$(ssh_guest "shasum -a 256 ~/Applications/Axle.app/Contents/MacOS/axle-agent 2>/dev/null | awk '{print \$1}'" || true)"
if [ "$GUEST_SHA" != "$HOST_SHA" ]; then
  echo "INVALID: binary_sha256_mismatch (host=$HOST_SHA guest=${GUEST_SHA:-missing})" >&2
  exit 2
fi

if ! ssh_guest "cd '$GUEST_REPO' && target/release/axle doctor" >/tmp/axle-guest-doctor.log 2>&1; then
  echo "INVALID: guest_preflight_failed (see /tmp/axle-guest-doctor.log)" >&2
  exit 2
fi

# Run mandatory gates inside the clean headless guest under explicit ForegroundExplicit policy.
GATE_LOG="/tmp/axle-guest-gates.log"
set +e
ssh_guest "cd '$GUEST_REPO' && AXLE_EXECUTION_POLICY=foreground_explicit tools/all-gates.sh --no-idle ${EXTRA_GATES[*]}" >"$GATE_LOG" 2>&1
GATE_RC=$?
set -e

if grep -qE "test_valid=false|tainted_by_user_input|monitoring_lost" "$GATE_LOG"; then
  echo "INVALID: guest_run_tainted (see $GATE_LOG)" >&2
  exit 2
fi

if [ "$GATE_RC" -eq 0 ]; then
  echo "PASS: all guest gates passed on $VM_NAME"
  exit 0
else
  echo "FAIL: guest gates exited with $GATE_RC (see $GATE_LOG)" >&2
  exit 1
fi
