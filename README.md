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
  <a href="https://github.com/Orellius/axle/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg" alt="License: AGPL-3.0"></a>
  <img src="https://img.shields.io/badge/platform-macOS%2014%2B-black.svg" alt="Platform: macOS 14+">
  <img src="https://img.shields.io/badge/MCP-7%20tools%20(~3.2k%20tokens)-green.svg" alt="MCP: 7 tools">
  <a href="https://glama.ai/mcp/servers/Orellius/axle"><img src="https://glama.ai/mcp/servers/Orellius/axle/badges/score.svg" alt="Glama MCP Server"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> &middot;
  <a href="#axle-vs-claude--chatgpt-computer-use">Comparison</a> &middot;
  <a href="#the-loop">The Loop</a> &middot;
  <a href="#mcp-tools">MCP Tools</a> &middot;
  <a href="#security">Security</a> &middot;
  <a href="#architecture">Architecture</a> &middot;
  <a href="#license">License</a>
</p>

---

**Axle** is a local macOS daemon (`Axle.app`) and stdio MCP server (`axle-mcp`) that reads windows as compact Accessibility lines, runs batched actions in the background with deterministic verification, and falls back to Apple Vision OCR and off-screen **Ghost Displays** (`CGVirtualDisplay`) for custom-drawn UIs.

Need signed-in browser automation alongside native macOS apps? Pair Axle with **[Tabwire](https://github.com/Orellius/tabwire)** (cross-browser Rust MCP for Chrome, Brave, Firefox, and Zen).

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

Both download the latest signed release ([`v0.4.0`](https://github.com/Orellius/axle/releases/latest)), verify its SHA-256 checksum, create a local `"Axle Local Signing"` keychain cert (so TCC grants survive upgrades), install `~/Applications/Axle.app` + LaunchAgent, and run `axle doctor`.

### Connect an MCP Client

Point any stdio MCP client (Gemini / Antigravity, Claude Desktop, Cursor, local models) at `~/Library/Application Support/axle/bin/axle-mcp`:

```json
{
  "mcpServers": {
    "axle": {
      "command": "/Users/<you>/Library/Application Support/axle/bin/axle-mcp"
    }
  }
}
```

<details>
<summary>Build from source (macOS 14+ & Rust toolchain)</summary>

```bash
git clone https://github.com/Orellius/axle.git
cd axle
tools/install.sh
```

Or step by step: `tools/build-app.sh` -> `target/release/axle install` -> `target/release/axle request-grants` -> `target/release/axle doctor`.

</details>

## Axle vs. Claude & ChatGPT Computer Use

| Capability | Axle (Open Source, Rust) | Claude Computer Use / Claude Code Desktop | ChatGPT Computer Use / Operator |
| :--- | :--- | :--- | :--- |
| **UI representation** | Native macOS AX tree + tiny diffs (**0 screenshots** on native apps) | Full-screen PNG every turn | Full-screen PNG (cloud VM) |
| **Latency & batching** | Multi-step batched `act` + QuickJS `run` in **1 round-trip** (ms) | 1 action -> screenshot round-trip per click (s) | 1 action -> screenshot round-trip per click (s) |
| **Token cost** | ~3.2k MCP schema tokens, 0 image tokens on native UI | High vision token burn per turn | High vision token burn per turn |
| **Focus & mouse** | **Background-first** + `UserIdleGuard` (**0 focus steals**) | Steals foreground focus & cursor | Cloud VM (cannot drive local Mac apps) |
| **Custom-drawn UI** | Dirty-rect `SCStream` + Vision OCR + off-screen **Ghost Display** (`CGVirtualDisplay`) with live PiP | Pixel coordinate guessing on main screen | Browser-only cloud sandbox |
| **Step verification** | Deterministic `confirmed` / `unverified` / `suspected_noop` + diff | Re-screenshot to check visually | Re-screenshot to check visually |
| **Safety** | Enforced in Rust OS daemon: `observe`-only default, mouse-only prompt, `HARD_DENY`, destructive hardlock, `LOCAL_PEERTOKEN`, `Esc` kill switch | Prompt / client-level checks | Cloud policy only |
| **Model lock-in** | **Any MCP model** (Gemini, Claude, GPT, local); 100% local, **AGPL-3.0** | Anthropic API + cloud uploads | OpenAI API + cloud VM |

## The Loop

`state` reads a window as indexed lines; `act` runs a batch, settles, verifies each step, and returns only the diff:

```text
# state {app: "fixture-app"}
<ui-data app="fixture-app">
[0] Window:StandardWindow "Axle Fixture" @0,0,640,512 act=Raise focused
  [1] StaticText "count" ="Count: 0" @21,51,198,22
  [2] Button "Press Me" @19,81,122,34 act=Press
  [5] TextField "name" @19,131,242,26 act=ShowMenu,Confirm settable
</ui-data>
```

```text
# act {app: "fixture-app", steps: [press 2, press 2, set_value 5 "axle"]}
1 press [2] ok via ax_press [confirmed] · 105 ms
2 press [2] ok via ax_press [confirmed] · 108 ms
3 set_value [5] ok via ax_set_value [confirmed] · 13 ms
settled in 155 ms (1 events) · total 540 ms
<ui-data app="fixture-app">
~ [1] StaticText "count" value "Count: 0" -> "Count: 2"
~ [5] TextField "name" value none -> "axle"
</ui-data>
```

## MCP Tools

7 tools (~3.2k schema tokens total), plus async `wait_ms` jobs and MCP Tasks (`2025-11-25`) for long waits:

| Tool | Purpose |
| :--- | :--- |
| `apps` | List running apps, window IDs, display geometry, and policy modes (`full`, `click`, `observe`, `deny`) |
| `open` | Open an app, file, or folder (blocks URLs, scripts, and executables) |
| `state` | Read a window as paged AX lines, diffs, incremental Vision `ocr` boxes, or `image` with numbered marks |
| `find` | Search the full AX tree by label, role, or identifier, including pruned branches |
| `act` | Run a batched sequence of steps, settle, verify each step, and return the diff |
| `zoom` | Return a crisp cropped region with a `capture_id` for exact coordinate targeting |
| `run` | Run a sandboxed QuickJS script (`app.find/act/read/ocr/wait`) in one call, or replay recorded workflows |

**Highlights:**
- **Menu Bar & Mode Switcher:** Toggle `Background Use` (protects your typing via `UserIdleGuard`) vs. `Front Use`, adjust per-app trust, or pause/cancel batches from the macOS Menu Bar.
- **Ghost Display + Live PiP:** Move custom-UI windows onto an off-screen 2x HiDPI `CGVirtualDisplay` with Metal acceleration, peek via PiP, and auto-restore frames on exit or `Esc`.
- **Watch Me Recorder:** Passively record workflows into parameterized `replay.js` + `SKILL.md` skills with typed text replaced by `{{input_N}}` placeholders (never saves raw text or passwords).

## Security

All guardrails run inside `Axle.app`, independent of the MCP client (see [`SECURITY.md`](SECURITY.md)):

- **Kernel-attested IPC:** Unix socket checks peer binaries with `LOCAL_PEERTOKEN` + `SecCodeCopyGuestWithAttributes` + a per-session 256-bit `session.cap`. No TCP ports are opened.
- **Default `observe`-only & human-only prompt:** Unlisted apps start read-only; upgrading opens a mouse-only panel that refuses clicks from Axle itself.
- **Hard deny & Destructive Hardlock:** Always refuses `AXSecureTextField`, password managers, Keychain Access, System Settings, privacy prompts, and policy-blocked destructive actions.
- **Prompt-injection fence & kill switch:** App text is wrapped in `<ui-data>` with stray tags neutralized; `Esc` / `axle stop` aborts immediately, releases held keys, and restores Ghost Displays. Logs are append-only and redact typed/pasted payloads.

## Architecture

```text
MCP Client / CLI (Antigravity, Claude Desktop, Cursor, local models)
       │ stdio (7 tools, ~3.2k schema tokens)
       ▼
   axle-mcp  ── Unix socket (JSON-RPC 2.0, LOCAL_PEERTOKEN + session.cap) ──▶  Axle.app (LaunchAgent)
   snapshot/diff cache, QuickJS `run`,                                          AX tree · Background input · SCStream
   async jobs / MCP Tasks, record/replay                                        Vision OCR · Ghost Display + Live PiP
                                                                                Menu Bar · Policy · Hardlock · Kill Switch
```

Zero private framework links (`otool -L`). Links only public macOS frameworks (`Accessibility`, `ScreenCaptureKit`, `Vision`, `AppKit`, `CoreGraphics`, `Security`); Ghost Display loads `CGVirtualDisplay*` at runtime via `objc_getClass`.

<details>
<summary>Workspace crates & development</summary>

- `crates/axle-core`: Pure AX tree model, diff, paging, fingerprints, verification, policy, and workflow engine
- `crates/axle-proto`: JSON-RPC 2.0 wire protocol (proto 4) and blocking Unix-socket client
- `crates/axle-agent`: `Axle.app` daemon (`ax`, `act`, `bg_input`, `peer_auth`, `stream_watch`, `incremental_ocr`, `ghost_display`, `menubar`, `policy`)
- `crates/axle-mcp`: MCP stdio server, snapshot/diff cache, QuickJS `run` sandbox, async jobs
- `crates/axle-cli`: `axle` CLI (`doctor`, `install`, `mode`, `tree`, `act`, `capture`, `ocr`, `stop`, `call`)
- `crates/fixture-app`: Cocoa test target for integration and fault-injection tests

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

311 passing Rust tests. PRs welcome: keep diffs scoped and never weaken `HARD_DENY`, `peer_auth`, `<ui-data>`, or `AXSecureTextField` protections.

</details>

## License

Licensed under the **GNU Affero General Public License v3.0** (`AGPL-3.0-only`). See [`LICENSE`](LICENSE).
