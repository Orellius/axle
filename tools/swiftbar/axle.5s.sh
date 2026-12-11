#!/usr/bin/env bash
# <xbar.title>Axle</xbar.title>
# <xbar.version>v1.1</xbar.version>
# <xbar.author>Axle</xbar.author>
# <xbar.desc>Control Axle's Background/Front Use mode, Smart Background Pointer, virtual cursor & live narration, stop switch, and agent lifecycle.</xbar.desc>
# <xbar.dependencies>bash</xbar.dependencies>
# <swiftbar.hideAbout>true</swiftbar.hideAbout>
# <swiftbar.hideRunInTerminal>true</swiftbar.hideRunInTerminal>
# <swiftbar.hideLastUpdated>true</swiftbar.hideLastUpdated>
# <swiftbar.hideDisablePlugin>false</swiftbar.hideDisablePlugin>
# <swiftbar.hideSwiftBar>false</swiftbar.hideSwiftBar>
#
# Install into SwiftBar (~/.swiftbar):
#   ln -sf "$(pwd)/tools/swiftbar/axle.5s.sh" "$HOME/.swiftbar/axle.5s.sh"
#
# Self-test (100% headless, never touches Axle.app or your real prefs.json):
#   tools/swiftbar/axle.5s.sh --self-test

set -euo pipefail

AXLE_APP="${AXLE_APP:-$HOME/Applications/Axle.app}"
AXLE_SUPPORT_DIR="$HOME/Library/Application Support/axle"
AXLE_PREFS_PATH="${AXLE_PREFS:-$AXLE_SUPPORT_DIR/prefs.json}"
AXLE_POLICY_PATH="${AXLE_POLICY:-$AXLE_SUPPORT_DIR/policy.json}"
AXLE_LOGS_DIR="$HOME/Library/Logs/axle"

resolve_axle_bin() {
  if [ -n "${AXLE_BIN:-}" ] && [ -x "${AXLE_BIN}" ]; then
    printf '%s\n' "$AXLE_BIN"
    return 0
  fi
  if [ -x "$AXLE_SUPPORT_DIR/bin/axle" ]; then
    printf '%s\n' "$AXLE_SUPPORT_DIR/bin/axle"
    return 0
  fi
  if command -v axle >/dev/null 2>&1; then
    command -v axle
    return 0
  fi
  local script_dir repo_bin
  script_dir="$(cd "$(dirname "$0")" && pwd)"
  repo_bin="$script_dir/../../target/release/axle"
  if [ -x "$repo_bin" ]; then
    printf '%s\n' "$repo_bin"
    return 0
  fi
  printf '%s\n' "$AXLE_SUPPORT_DIR/bin/axle"
}

read_prefs() {
  local prefs_file="$1"
  local use_mode="background"
  local cursor_overlay="true"
  local live_narration="true"
  local smart_bg_pointer="false"

  if [ -f "$prefs_file" ]; then
    local parsed=""
    if command -v python3 >/dev/null 2>&1; then
      parsed="$(python3 - "$prefs_file" <<'PY' 2>/dev/null || true
import json, sys
try:
    d = json.load(open(sys.argv[1]))
    m = str(d.get("use_mode", "background")).strip().lower()
    if m not in ("background", "front"):
        m = "background"
    ov = "true" if bool(d.get("cursor_overlay", True)) else "false"
    nar = "true" if bool(d.get("live_narration", True)) else "false"
    bg = "true" if bool(d.get("smart_bg_pointer", False)) else "false"
    print(f"{m} {ov} {nar} {bg}")
except Exception:
    print("background true true false")
PY
)"
    fi
    if [ -n "$parsed" ]; then
      read -r use_mode cursor_overlay live_narration smart_bg_pointer <<<"$parsed"
    fi
  fi

  case "${AXLE_OVERLAY:-}" in
    0|false|FALSE|off|OFF|no|NO) cursor_overlay="false" ;;
    1|true|TRUE|on|ON|yes|YES) cursor_overlay="true" ;;
  esac

  case "${AXLE_NARRATION:-}" in
    0|false|FALSE|off|OFF|no|NO) live_narration="false" ;;
    1|true|TRUE|on|ON|yes|YES) live_narration="true" ;;
  esac

  case "${AXLE_BG_POINTER:-}" in
    0|false|FALSE|off|OFF|no|NO) smart_bg_pointer="false" ;;
    1|true|TRUE|on|ON|yes|YES) smart_bg_pointer="true" ;;
  esac

  printf '%s %s %s %s\n' "$use_mode" "$cursor_overlay" "$live_narration" "$smart_bg_pointer"
}

detect_running() {
  if [ -n "${AXLE_SWIFTBAR_MOCK_RUNNING:-}" ]; then
    [ "$AXLE_SWIFTBAR_MOCK_RUNNING" = "1" ]
    return
  fi
  pgrep -f "Axle.app/Contents/MacOS/axle-agent" >/dev/null 2>&1
}

render_menu() {
  local axle_bin="$1"
  local prefs_file="$2"
  local use_mode cursor_overlay live_narration smart_bg_pointer
  read -r use_mode cursor_overlay live_narration smart_bg_pointer <<<"$(read_prefs "$prefs_file")"

  local running=0
  if detect_running; then
    running=1
  fi

  local mode_label mode_short
  if [ "$use_mode" = "front" ]; then
    mode_label="Front Use"
    mode_short="FG"
  else
    mode_label="Background Use"
    mode_short="BG"
  fi

  # Read live topbar status snapshot written by Axle.app (if available)
  local live_topbar=""
  local status_file="${AXLE_STATUS_PATH:-$AXLE_SUPPORT_DIR/status.json}"
  if [ "$running" -eq 1 ] && [ -f "$status_file" ] && command -v python3 >/dev/null 2>&1; then
    live_topbar="$(python3 - "$status_file" <<'PY' 2>/dev/null || true
import json, sys
try:
    d = json.load(open(sys.argv[1]))
    t = str(d.get("topbar", "")).strip()
    if t:
        print(t)
except Exception:
    pass
PY
)"
  fi

  # Top bar item (native SF Symbol adapts to Light & Dark menu bars)
  if [ "$running" -eq 1 ]; then
    if [ -n "$live_topbar" ]; then
      echo "Axle $live_topbar | sfimage=cursorarrow.rays"
    else
      echo "Axle $mode_short | sfimage=cursorarrow.rays"
    fi
  else
    echo "Axle Off | sfimage=cursorarrow"
  fi

  echo "---"
  if [ "$running" -eq 1 ]; then
    echo "Axle · Running ($mode_label)"
  else
    echo "Axle · Stopped ($mode_label)"
  fi

  echo "---"
  if [ "$use_mode" = "background" ]; then
    echo "Background Use | checked=true bash=\"$axle_bin\" param1=mode param2=background terminal=false refresh=true"
    echo "Front Use | checked=false bash=\"$axle_bin\" param1=mode param2=front terminal=false refresh=true"
  else
    echo "Background Use | checked=false bash=\"$axle_bin\" param1=mode param2=background terminal=false refresh=true"
    echo "Front Use | checked=true bash=\"$axle_bin\" param1=mode param2=front terminal=false refresh=true"
  fi

  if [ "$smart_bg_pointer" = "true" ]; then
    echo "Smart Background Pointer (S9b): On | checked=true bash=\"$axle_bin\" param1=bg-pointer param2=off terminal=false refresh=true"
  else
    echo "Smart Background Pointer (S9b): Off | checked=false bash=\"$axle_bin\" param1=bg-pointer param2=on terminal=false refresh=true"
  fi

  echo "---"
  if [ "$cursor_overlay" = "true" ]; then
    echo "Cursor Indicator: On | checked=true bash=\"$axle_bin\" param1=overlay param2=off terminal=false refresh=true"
  else
    echo "Cursor Indicator: Off | checked=false bash=\"$axle_bin\" param1=overlay param2=on terminal=false refresh=true"
  fi

  if [ "$live_narration" = "true" ]; then
    echo "Live Step Narration: On | checked=true bash=\"$axle_bin\" param1=narration param2=off terminal=false refresh=true"
  else
    echo "Live Step Narration: Off | checked=false bash=\"$axle_bin\" param1=narration param2=on terminal=false refresh=true"
  fi

  if [ "$running" -eq 1 ]; then
    echo "Stop Action (Esc) | bash=\"$axle_bin\" param1=stop terminal=false refresh=true"
  fi

  echo "---"
  local policy_target="$AXLE_POLICY_PATH"
  if [ ! -e "$policy_target" ]; then
    policy_target="$AXLE_SUPPORT_DIR"
  fi
  echo "Open Policy File… | bash=/usr/bin/open param1=\"$policy_target\" terminal=false"
  echo "Open Logs Folder… | bash=/usr/bin/open param1=\"$AXLE_LOGS_DIR\" terminal=false"

  echo "---"
  if [ "$running" -eq 1 ]; then
    echo "Quit Axle | bash=\"$axle_bin\" param1=quit terminal=false refresh=true"
  else
    echo "Start Axle | bash=/usr/bin/open param1=-g param2=\"$AXLE_APP\" terminal=false refresh=true"
  fi
}

run_self_test() {
  local prefs out
  _SELF_TEST_TMPDIR="$(mktemp -d "${TMPDIR:-/tmp}/axle-swiftbar-test.XXXXXX")"
  trap 'rm -rf "${_SELF_TEST_TMPDIR:-}"' EXIT
  prefs="$_SELF_TEST_TMPDIR/prefs.json"

  # Case 1: absent prefs (defaults: background + overlay on + narration on + bg-pointer off), running
  out="$(AXLE_OVERLAY="" AXLE_NARRATION="" AXLE_BG_POINTER="" AXLE_SWIFTBAR_MOCK_RUNNING=1 render_menu "/usr/local/bin/axle" "$prefs")"
  grep -q "^Axle BG | sfimage=cursorarrow.rays$" <<<"$out" || { echo "FAIL: case 1 header: $out" >&2; exit 1; }
  grep -q "^---$" <<<"$out" || { echo "FAIL: case 1 separator" >&2; exit 1; }
  grep -q 'Background Use | checked=true bash="/usr/local/bin/axle" param1=mode param2=background terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 bg item" >&2; exit 1; }
  grep -q 'Front Use | checked=false bash="/usr/local/bin/axle" param1=mode param2=front terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 front item" >&2; exit 1; }
  grep -q 'Smart Background Pointer (S9b): Off | checked=false bash="/usr/local/bin/axle" param1=bg-pointer param2=on terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 bg-pointer item" >&2; exit 1; }
  grep -q 'Cursor Indicator: On | checked=true bash="/usr/local/bin/axle" param1=overlay param2=off terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 overlay item" >&2; exit 1; }
  grep -q 'Live Step Narration: On | checked=true bash="/usr/local/bin/axle" param1=narration param2=off terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 narration item" >&2; exit 1; }
  grep -q 'Stop Action (Esc) | bash="/usr/local/bin/axle" param1=stop terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 stop item" >&2; exit 1; }
  grep -q 'Quit Axle | bash="/usr/local/bin/axle" param1=quit terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 1 quit item" >&2; exit 1; }

  # Case 2: front mode + overlay off + narration off + smart bg-pointer on, stopped
  printf '{"use_mode":"front","cursor_overlay":false,"live_narration":false,"smart_bg_pointer":true}\n' >"$prefs"
  out="$(AXLE_OVERLAY="" AXLE_NARRATION="" AXLE_BG_POINTER="" AXLE_SWIFTBAR_MOCK_RUNNING=0 render_menu "/usr/local/bin/axle" "$prefs")"
  grep -q "^Axle Off | sfimage=cursorarrow$" <<<"$out" || { echo "FAIL: case 2 header: $out" >&2; exit 1; }
  grep -q "^Axle · Stopped (Front Use)$" <<<"$out" || { echo "FAIL: case 2 status" >&2; exit 1; }
  grep -q 'Front Use | checked=true bash="/usr/local/bin/axle" param1=mode param2=front terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 2 front checked" >&2; exit 1; }
  grep -q 'Smart Background Pointer (S9b): On | checked=true bash="/usr/local/bin/axle" param1=bg-pointer param2=off terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 2 bg-pointer on" >&2; exit 1; }
  grep -q 'Cursor Indicator: Off | checked=false bash="/usr/local/bin/axle" param1=overlay param2=on terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 2 overlay off" >&2; exit 1; }
  grep -q 'Live Step Narration: Off | checked=false bash="/usr/local/bin/axle" param1=narration param2=on terminal=false refresh=true' <<<"$out" || { echo "FAIL: case 2 narration off" >&2; exit 1; }
  grep -q 'Start Axle | bash=/usr/bin/open param1=-g' <<<"$out" || { echo "FAIL: case 2 start item" >&2; exit 1; }
  if grep -q 'Stop Action (Esc)' <<<"$out"; then
    echo "FAIL: case 2 should omit Stop Action when stopped" >&2
    exit 1
  fi

  # Case 3: legacy 2-field prefs.json preserves backward-compatible defaults for new fields
  printf '{"use_mode":"front","cursor_overlay":false}\n' >"$prefs"
  out="$(AXLE_OVERLAY="" AXLE_NARRATION="" AXLE_BG_POINTER="" AXLE_SWIFTBAR_MOCK_RUNNING=1 render_menu "/usr/local/bin/axle" "$prefs")"
  grep -q 'Live Step Narration: On | checked=true' <<<"$out" || { echo "FAIL: case 3 legacy narration default" >&2; exit 1; }
  grep -q 'Smart Background Pointer (S9b): Off | checked=false' <<<"$out" || { echo "FAIL: case 3 legacy bg-pointer default" >&2; exit 1; }

  # Case 4: malformed prefs.json falls back safely to defaults
  printf '{broken json' >"$prefs"
  out="$(AXLE_OVERLAY="" AXLE_NARRATION="" AXLE_BG_POINTER="" AXLE_SWIFTBAR_MOCK_RUNNING=1 render_menu "/usr/local/bin/axle" "$prefs")"
  grep -q "^Axle BG | sfimage=cursorarrow.rays$" <<<"$out" || { echo "FAIL: case 4 corrupt fallback" >&2; exit 1; }
  grep -q 'Cursor Indicator: On | checked=true' <<<"$out" || { echo "FAIL: case 4 overlay default" >&2; exit 1; }
  grep -q 'Live Step Narration: On | checked=true' <<<"$out" || { echo "FAIL: case 4 narration default" >&2; exit 1; }
  grep -q 'Smart Background Pointer (S9b): Off | checked=false' <<<"$out" || { echo "FAIL: case 4 bg-pointer default" >&2; exit 1; }

  echo "ok: axle.5s.sh self-test passed (4/4 cases)"
}

if [ "${1:-}" = "--self-test" ]; then
  run_self_test
  exit 0
fi

AXLE_RESOLVED="$(resolve_axle_bin)"
render_menu "$AXLE_RESOLVED" "$AXLE_PREFS_PATH"
