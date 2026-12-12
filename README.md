<p align="center">
  <img src="assets/icon/png/icon_256.png" width="128" height="128" alt="Axle icon">
</p>

<h1 align="center">axle</h1>

<p align="center">
  <strong>Accessibility-first macOS automation for AI agents, written in Rust.</strong><br>
  Drive native macOS apps through the Accessibility tree before touching pixels.
</p>

<p align="center">
  <a href="https://github.com/Orellius/axle/releases/latest"><img src="https://img.shields.io/github/v/release/Orellius/axle?label=release&color=blue" alt="Latest Release"></a>
  <a href="https://github.com/Orellius/axle/actions/workflows/ci.yml"><img src="https://github.com/Orellius/axle/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg" alt="License: AGPL-3.0"></a>
  <img src="https://img.shields.io/badge/platform-macOS%2014%2B-black.svg" alt="Platform: macOS 14+">
  <img src="https://img.shields.io/badge/MCP-7%20tools%20(~3.2k%20tokens)-green.svg" alt="MCP: 7 tools">
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> &middot;
  <a href="#axle-vs-claude--chatgpt-computer-use">Comparison</a> &middot;
  <a href="#the-loop">The Loop</a> &middot;
  <a href="#mcp-tools">MCP Tools</a> &middot;
  <a href="#security--guardrails">Security</a> &middot;
  <a href="#architecture">Architecture</a> &middot;
  <a href="#license">License</a>
</p>

---

**Axle** is a native macOS agent (`Axle.app`), MCP server (`axle-mcp`), and CLI (`axle`) that lets AI agents inspect and control macOS desktop apps without relying on screenshot loops. It reads windows as compact indexed Accessibility lines, executes batched actions with deterministic post-step verification, and returns a small **diff** of what changed.

When an app renders custom UI with no Accessibility tree (game engines, canvases, Qt panels), Axle climbs an observation ladder: on-demand `SCStream` dirty-rect watching, fast-first Apple Vision OCR, cropped `zoom` regions, and optional off-screen **Ghost Display** (`CGVirtualDisplay`) isolation.

<p align="center">
  <img src="assets/demo.gif" width="840" alt="Axle live macOS demo: batched AX actions, click and canvas drag with verified diffs">
</p>

## Quick Start

### Fast Install (Apple Silicon, No Rust Required)

**Via Homebrew:**

```bash
brew install orellius/tap/axle
axle-setup
```

**Or one-line installer:**

```bash
curl -fsSL https://raw.githubusercontent.com/Orellius/axle/main/tools/install-release.sh | bash
```

Both install the latest GitHub Release ([`v0.4.0`](https://github.com/Orellius/axle/releases/latest)), verify its SHA-256 checksum, create a local `"Axle Local Signing"` certificate in your login keychain (so Accessibility and Screen Recording grants survive upgrades), sign `~/Applications/Axle.app` + LaunchAgent, and run `axle doctor`.

### Connect an MCP Client

Point any stdio MCP client (Gemini / Antigravity, Claude Desktop, Cursor, custom agents) at `~/Library/Application Support/axle/bin/axle-mcp`:

```json
{
  "mcpServers": {
    "axle": {
      "command": "/Users/<you>/Library/Application Support/axle/bin/axle-mcp"
    }
  }
}
```

For **Antigravity**, `install-release.sh` installs the bundled plugin automatically (or copy [`plugin/`](plugin/) to `~/.gemini/config/plugins/axle`).

### Build from Source

Requires macOS 14+ and a Rust toolchain (`rustup` / `cargo`):

```bash
git clone https://github.com/Orellius/axle.git
cd axle
tools/install.sh
```

<details>
<summary>Manual step-by-step source install</summary>

```bash
# 1. Build, sign, and install ~/Applications/Axle.app + binaries into ~/Library/Application Support/axle/bin
tools/build-app.sh

# 2. Install the LaunchAgent (starts at login; clean quit stays stopped, crashes restart)
target/release/axle install

# 3. Grant Accessibility and Screen & System Audio Recording in System Settings -> Privacy & Security
target/release/axle request-grants

# 4. Verify all checks pass
target/release/axle doctor
```

</details>

## Axle vs. Claude & ChatGPT Computer Use

| Capability | Axle (Open Source, Rust) | Claude Computer Use / Claude Code Desktop | ChatGPT Computer Use / Operator |
| :--- | :--- | :--- | :--- |
| **Primary UI representation** | Native macOS Accessibility tree + minimal diffs (**0 screenshots** on native apps) | Full-screen PNG screenshots every turn | Full-screen PNG screenshots every turn (cloud browser/VM) |
| **Action batching & latency** | Multi-step batched `act` + QuickJS `run` loops in **1 round-trip** (hundreds of ms) | 1 action -> screenshot -> vision round-trip per step (seconds per click) | 1 action -> screenshot -> vision round-trip per step (seconds per click) |
| **Token cost per task** | Compact text lines + diffs (~3.2k MCP schema tokens, 0 image tokens on native UI) | High vision token burn per full-screen PNG every turn | High vision token burn per full-screen PNG every turn |
| **Focus & your mouse** | **Background-first** AX/key delivery + `UserIdleGuard` (**0 focus steals**) | Steals foreground focus and hijacks your cursor | Runs in an isolated cloud VM (cannot drive your local Mac apps) |
| **Custom-drawn UIs (Qt, canvases, engines)** | Dirty-rect `SCStream` + Apple Vision OCR + off-screen **Ghost Display** (`CGVirtualDisplay`) with live PiP | Raw pixel coordinate guessing on your main display | No access to local macOS native/GPU apps |
| **Step verification** | Deterministic `confirmed` / `unverified` / `suspected_noop` + tree diff | Must take another screenshot and visually re-check | Must take another screenshot and visually re-check |
| **Safety enforcement** | Enforced in Rust inside `Axle.app`: `observe`-only default, mouse-only grant prompt, `HARD_DENY` password managers, destructive hardlock, `LOCAL_PEERTOKEN` IPC auth, hardware `Esc` kill switch | Mostly prompt/client-level confirmation | Cloud sandbox policies (not local OS-level daemon control) |
| **Model & privacy lock-in** | **Model-agnostic MCP** (Gemini, Claude, GPT, local models); 100% local on your Mac, redacted logs, **AGPL-3.0** | Locked to Anthropic API + cloud vision uploads | Locked to OpenAI API + cloud VM |

## The Loop

`state` reads a window as indexed lines; `act` runs a batch, settles, verifies each step, and returns only what changed.

**1. Read window state** (`state {app: "fixture-app", window: "Axle Fixture"}`):

```text
# fixture-app (pid 60996) · window 25463 "Axle Fixture" 640x512 · mode full · 29 nodes
<ui-data app="fixture-app">
[0] Window:StandardWindow "Axle Fixture" @0,0,640,512 act=Raise focused
  [1] StaticText "count" ="Count: 0" @21,51,198,22
  [2] Button "Press Me" @19,81,122,34 act=Press
  [3] CheckBox "Remember" ="0" @159,87,122,22 act=Press
  [4] PopUpButton "size" ="Small" @299,83,142,28 act=ShowMenu,Press
  [5] TextField "name" @19,131,242,26 act=ShowMenu,Confirm settable
  ...
</ui-data>
```

**2. Execute a verified batch** (`act {app: "fixture-app", steps: [press 2, press 2, set_value 5 "axle"]}`):

```text
1 press [2] ok via ax_press [confirmed] · 105 ms
2 press [2] ok via ax_press [confirmed] · 108 ms
3 set_value [5] ok via ax_set_value [confirmed] · 13 ms
settled in 155 ms (1 events) · total 540 ms
# fixture-app (pid 60996) · window 25463 "Axle Fixture" 640x512 · mode full · 29 nodes · diff since your last look: 2 change(s)
<ui-data app="fixture-app">
~ [1] StaticText "count" value "Count: 0" -> "Count: 2"
~ [5] TextField "name" value none -> "axle"
</ui-data>
```

## MCP Tools

Axle exposes **7 tools** with a compact schema footprint (~3.2k tokens total), plus support for async `wait_ms` jobs and MCP Tasks (`2025-11-25`) for long-running waits:

| Tool | Purpose |
| :--- | :--- |
| `apps` | List running apps, window IDs, display geometry, and active policy modes (`full`, `click`, `observe`, `deny`) |
| `open` | Open an app, file, or folder (blocks URLs, scripts, and executables) |
| `state` | Read a window as paged indexed lines, diffs since last look, incremental Apple Vision `ocr` boxes, or `image` with numbered marks |
| `find` | Search the full accessibility tree by label, role, or identifier, including pruned branches |
| `act` | Run a batch of steps against one window, settle, verify each step (`confirmed` / `unverified` / `suspected_noop`), and return the diff |
| `zoom` | Return a crisp cropped region with a `capture_id` for exact coordinate targeting |
| `run` | Execute a sandboxed QuickJS script (`app.find/act/read/ocr/wait`) for loops/branching in one call, or save/replay recorded workflows |

**Observation ladder:** climb only when needed:
`diff` -> `state mode=tree` -> `find` -> `state mode=ocr` -> `zoom` -> `state mode=image`.

**Supported `act` steps:** `press`, `click`, `drag` (including cross-window `to_app` / `to_window`), `set_value`, `select_text`, `action`, `focus`, `scroll`, `key`, `type`, `paste` (restores clipboard), `menu`, `wait_for`, `wait_for_change` (zero-token reactive watcher for `text_appear`, `text_disappear`, `pixels_idle`, `pixels_changed`, `ax_changed`), `wait`, `read`, and `raise`.

## Native macOS Controls & Ghost Display

`Axle.app` runs a native `NSStatusBar` menu bar item (a synchronized SwiftBar companion is also included at [`tools/swiftbar/axle.5s.sh`](tools/swiftbar/axle.5s.sh)):

- **Mode Switcher (`Background Use` / `Front Use`):** Persisted in `~/Library/Application Support/axle/prefs.json` (or via `axle mode [background|front]`). `Background Use` protects active keyboard/mouse input with `UserIdleGuard`; `Front Use` grants direct foreground control.
- **Topbar Status & Virtual Cursor:** Live step narration appears in the Menu Bar status (with typed text and passwords redacted). The optional click-through `NSWindowSharingNone` Virtual Cursor glides to target coordinates without appearing in ScreenCaptureKit or OCR captures.
- **Apps & Trust:** Live submenu of running apps with one-click `Observe`, `Click`, `Full`, `Temp 30m Full`, and `Move to Ghost Display` controls.
- **Ghost Display (`CGVirtualDisplay`) + Live PiP Peek:** Move custom-UI windows onto an off-screen 2x HiDPI virtual display with Metal GPU acceleration, inspect them live from a Picture-in-Picture window, and restore exact window frames automatically on detach, stop, or exit.
- **Workflows (Watch Me):** Passively record user clicks and action chords into parameterized `replay.js` + `SKILL.md` skills under `~/Library/Application Support/axle/recordings/`. Typed text is stored as `{{input_N}}` placeholders and never saved raw; password fields and `HARD_DENY` apps are skipped.
- **Pause / Resume & Clean Quit:** Pause active batches from the Menu Bar, cancel immediately with `Esc`, or click **Quit Axle** for a graceful shutdown.

## Security & Guardrails

All guardrails are enforced inside `Axle.app`, independent of the MCP client:

- **Kernel-attested IPC peer auth:** The Unix domain socket verifies connecting binaries via `LOCAL_PEERTOKEN` + `SecCodeCopyGuestWithAttributes` against the local signing identity, plus a per-session 256-bit `session.cap` token (`0600`). No TCP ports are opened.
- **Default `observe`-only policy:** Unlisted apps start read-only. Terminals and IDEs default to `click`, browsers to `observe`. Every batch is checked before step 1 runs.
- **Human-only grant prompt:** Upgrading an app's mode opens a non-activating, mouse-only panel (`Deny` / `Allow for this session` / `Always allow`). Axle refuses clicks on its own prompt and blocks new batches while a prompt is visible.
- **Hard deny list & Destructive Hardlock:** Always refuses Axle itself, password fields (`AXSecureTextField`), Keychain Access, password managers, System Settings, system privacy/login prompts, and destructive actions guarded by policy.
- **Prompt injection boundary (`<ui-data>`):** Every string read from a target app (tree, diff, OCR, `find`, `run`) is wrapped inside `<ui-data>` with stray tags neutralized.
- **Hardware kill switch (`Esc` / `axle stop`):** Immediately aborts batches, scripts, paused runs, and watchers, releases held keys/buttons, and restores Ghost Displays.
- **Append-only redacted logs:** `~/Library/Logs/axle/agent.log` and `mcp.log` never log raw typed/pasted text or watched strings (lengths/summaries only).

For vulnerability reporting, see [`SECURITY.md`](SECURITY.md).

## Architecture

```text
MCP Client / CLI (Antigravity, Claude Desktop, Cursor, custom stdio client)
       │ stdio (7 tools, ~3.2k schema tokens)
       ▼
   axle-mcp  ── Unix socket (JSON-RPC 2.0, proto 4, LOCAL_PEERTOKEN + session.cap) ──▶  Axle.app (LaunchAgent)
   snapshot cache, diffs, paging,                                                        AX tree · Background input
   QuickJS `run` sandbox, async jobs,                                                    SCStream watcher · Incremental OCR
   record/replay                                                                         CGVirtualDisplay Ghost + Live PiP
                                                                                         Menu Bar · Virtual Cursor · Watch Me
                                                                                         Policy · Hardlock · Kill Switch
                                                                                                │
                                           Public macOS Frameworks Linked (0 private links in `otool -L`):
                                           Accessibility · ScreenCaptureKit · Vision · AppKit · CoreGraphics · Security
                                           (Ghost Display uses CoreGraphics' undocumented `CGVirtualDisplay*` ObjC
                                            classes via `objc_getClass`; experimental SkyLight SPIs are opt-in via `dlopen`)
```

Workspace crates in `crates/`:

| Crate | Role |
| :--- | :--- |
| `axle-core` | Pure AX tree model, serializer, diff, paging, fingerprints, queries, `ocr_cache`, `verify`, `prefs`, `watch`, `workflow`, and `policy` |
| `axle-proto` | JSON-RPC 2.0 wire protocol (protocol 4), fixed paths, blocking Unix-socket client |
| `axle-agent` | `Axle.app` daemon: AX walk, `act`, `bg_input`, `peer_auth`, `stream_watch`, `incremental_ocr`, `ghost_display`, `ghost_pip`, `watcher`, `watch_me`, `overlay`, `menubar`, `policy`, `shutdown` |
| `axle-mcp` | MCP stdio server: 7 tools, snapshot/diff cache, QuickJS `run` sandbox, async jobs / MCP Tasks, record/replay |
| `axle-cli` | `axle` CLI (`doctor`, `install`, `mode`, `overlay`, `narration`, `bg-pointer`, `quit`, `tree`, `act`, `capture`, `ocr`, `stop`, `call`) |
| `fixture-app` | Cocoa test target with known AX tree, custom-drawn canvas (`--drawn`), editor (`--editor`), and escaping fixtures (`--hostile`) |

## Development & Testing

```bash
# Run all unit, golden, protocol, and fault-injection tests (no GUI or grants required)
cargo test --workspace

# Run SwiftBar companion self-tests
tools/swiftbar/axle.5s.sh --self-test
```

Currently **311 Rust tests** and **4 SwiftBar self-tests** pass out of the box. For isolated end-to-end GUI testing without touching host focus, mouse, or clipboard, see [`tools/axle-runner.sh`](tools/axle-runner.sh) (headless `tart` macOS VM runner).

## Contributing

Contributions are welcome. Because Axle holds macOS Accessibility and Screen Recording grants:

- Run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` before opening a PR.
- Keep diffs scoped to the change and include focused tests for behavior or policy changes.
- Never weaken `HARD_DENY`, `peer_auth`, `<ui-data>` isolation, or `AXSecureTextField` protections.

## License

Axle is licensed under the **GNU Affero General Public License v3.0** (`AGPL-3.0-only`). See [`LICENSE`](LICENSE) for the full text.

If you modify Axle and run it as a network service or distribute modified versions, you must make the corresponding source code available under the same AGPL-3.0 license.
