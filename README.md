<p align="center">
  <img src="assets/icon/png/icon_256.png" width="128" height="128" alt="axle: precision macOS automation icon">
</p>

# axle

**Axle** drives native macOS applications through their **Accessibility tree** before touching pixels. It reads a window as compact indexed lines, executes batched steps with deterministic post-step verification, and returns a small **diff** of what changed. Custom-drawn UI (game engines, canvases, Qt panels) is handled through an on-demand `SCStream` dirty-rect watcher, incremental Vision OCR, and optional off-screen **Ghost Display** (`CGVirtualDisplay`) isolation.

It ships as a native Rust macOS agent (`Axle.app`, `v0.3.0`), an MCP server with **7 focused tools** (`apps`, `open`, `state`, `find`, `act`, `zoom`, `run`), a CLI (`axle`), a native macOS Menu Bar controller, a Screen Edge Glow + Virtual Cursor overlay, and a native **Antigravity** plugin ([`plugin/`](plugin/)). macOS only, zero private framework links (`otool -L`).

## Highlights (`v0.3.0`)

- **Compact MCP schema footprint:** 12,795 chars (~3.2k tokens across 7 tools), keeping context usage tiny before the first action.
- **Background-first input with real-user protection:** Accessibility actions and background keyboard delivery run with **0 focus steals**. Unrequested foreground fallback is guarded by a real-user HID `UserIdleGuard` that ignores Axle's own tagged synthetic events, with an opt-in signed background pointer mode (`Smart Background Pointer`).
- **On-demand `SCStream` + Fast-First Incremental Vision OCR:** 0 active capture streams while idle, automatic 15 s teardown, box-union dirty-rect cropping so partial updates never slice text lines, fast-first Vision OCR with automatic accurate fallback, and relative `next_column` / `right_of` anchors for property grids.
- **Ghost Display (`CGVirtualDisplay`) + Live PiP Peek:** Move custom-UI windows onto an off-screen 2x HiDPI virtual display with full Metal GPU acceleration, inspect them live from a Picture-in-Picture window in the Menu Bar, and restore exact window frames automatically on detach, stop, or exit.
- **Native macOS Menu Bar, Screen Edge Glow & Virtual Cursor Overlay:** Click the top Menu Bar `AX` icon to switch persistently between **Background Use** and **Front Use**, toggle the soft inner **Screen Edge Glow** (plus Front-only Target Window Halo), live step narration, and the click-through `NSWindowSharingNone` Virtual Cursor, **Pause / Resume** active batches, adjust per-app trust (`Apps & Trust`), inspect or cancel zero-token watchers, record workflows with **Watch Me** (discoverable via `run {list: true}`), or **Quit Axle** cleanly.
- **Deterministic Step Verification:** Every step in `act` reports `confirmed`, `unverified`, or `suspected_noop`, with actionable `hint` and structured `next_call` suggestions when a mutation needs follow-up.

## The Loop

`state` reads a window as indexed lines; `act` runs a batch, settles, verifies each step, and returns the diff.

`state {app: "fixture-app", window: "Axle Fixture"}`:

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

`act {app: "fixture-app", steps: [press 2, press 2, set_value 5 "axle"]}`:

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

## The Seven MCP Tools

| Tool | Role |
| :--- | :--- |
| `apps` | Running apps, window IDs, display geometry, and each app's active policy mode (`full`, `click`, `observe`, `deny`) |
| `open` | Open an app, file, or folder (blocks URLs, scripts, and executables) |
| `state` | Read a window as paged indexed lines, diffs since last look, incremental Vision `ocr` boxes, or `image` with numbered marks |
| `find` | Search the full accessibility tree by label, role, or identifier, including pruned branches |
| `act` | Run a batch of steps against one window, settle, verify each step (`confirmed` / `unverified` / `suspected_noop`), and return the diff |
| `zoom` | Crisp region crop returned with a `capture_id` for coordinate targeting |
| `run` | Sandboxed QuickJS script (`app.find/act/read/ocr/wait`) for loops and branching in one call, plus saving and replaying recorded workflows |

**Steps in `act`:** `press`, `click`, `drag`, `set_value`, `select_text`, `action`, `focus`, `scroll`, `key`, `type`, `paste` (restores the user's clipboard), `menu`, `wait_for`, `wait_for_change` (reactive zero-token watcher for `text_appear`, `text_disappear`, `pixels_idle`, `pixels_changed`, or `ax_changed`), `wait`, `read`, and `raise`.

**Observation ladder:** climb only as needed: `diff` -> `state mode=tree` -> `find` -> `state mode=ocr` -> `zoom` -> `state mode=image`.

## Topbar Controls & Visual Feedback

`Axle.app` mounts a native `NSStatusBar` menu bar item so every control is one click away (a synchronized SwiftBar plugin is also available at [`tools/swiftbar/axle.5s.sh`](tools/swiftbar/axle.5s.sh)):

- **Mode Switcher (`Background Use` / `Front Use`):** Persisted in `~/Library/Application Support/axle/prefs.json` (also controlled via `axle mode [background|front]`). `Background Use` protects active keyboard/mouse input via `UserIdleGuard`; `Front Use` hands foreground control to Axle directly.
- **Live Narration, Virtual Cursor & Pause/Resume:** Floating `NSWindowSharingNone` (invisible to ScreenCaptureKit and OCR), click-through Activity Pill and vector Virtual Cursor show live step narration (with typed text and passwords redacted) and click pulse rings. Pause mid-batch from the Menu Bar to take over, then resume or cancel with `Esc`.
- **Apps & Trust:** Live submenu of running apps with one-click `Observe`, `Click`, `Full`, `Temp 30m Full`, and `Move to Ghost Display` controls (`HARD_DENY` apps remain locked).
- **Ghost Display:** Create/inspect off-screen virtual displays, open the live Picture-in-Picture preview (`Peek Ghost Display`), pull all windows back to the main display, or destroy the virtual display.
- **Workflows (Watch Me):** Passively record user clicks and action chords into parameterized `replay.js` + `SKILL.md` skills under `~/Library/Application Support/axle/recordings/`. Typed text is parameterized as `{{input_N}}` placeholders and never saved raw; `AXSecureTextField` and `HARD_DENY` apps are skipped completely.
- **Watchers & Clean Quit:** View or cancel active `wait_for_change` watchers, open `policy.json` or logs, or click **Quit Axle** (graceful `SIGTERM` / exit `0`, respecting LaunchAgent `KeepAlive: { SuccessfulExit: false }`).

## Safety

Guardrails are enforced inside `Axle.app`, independent of the MCP client.

- **Default observe-only:** Unlisted apps start in `observe` mode. Terminals and IDEs default to `click`, browsers to `observe`. Every batch is checked before step 1 runs.
- **Human-only grant prompt:** When a batch needs a higher mode, Axle opens a non-activating, mouse-only panel ("Axle wants to click in <App>"): `Deny` / `Allow for this session` / `Always allow`. Axle refuses clicks on its own prompt and refuses new batches while a prompt is visible.
- **Hard deny list:** Always refused regardless of policy: Axle itself, password fields (`AXSecureTextField`), Keychain Access and password managers, System Settings, system privacy/login prompts, and Antigravity itself (`com.google.antigravity`).
- **Prompt injection boundary (`<ui-data>`):** Every string read from a target app (tree, diff, OCR, `find`, `run` output) is wrapped inside `<ui-data>` with stray tags broken.
- **Hardware kill switch (`Esc` / `axle stop`):** Immediately aborts batches, scripts, paused batches, and watchers, releases any held buttons/modifiers, and restores Ghost Displays.
- **Append-only redacted logs:** `~/Library/Logs/axle/agent.log` and `mcp.log` are append-only; typed/pasted payloads and watched strings are logged by length/summary only. Zero private framework links (`otool -L`).

## Architecture

```text
Antigravity (or any MCP Client / CLI)
       │ stdio (7 tools, ~3.2k schema tokens)
       ▼
   axle-mcp  ──unix socket (JSON-RPC 2.0, proto 4)──▶  Axle.app (LaunchAgent)
   snapshot cache, diffs, paging,                       AX tree · Background input
   QuickJS `run` sandbox, record/replay                 SCStream watcher · Incremental OCR
                                                        CGVirtualDisplay Ghost + Live PiP
                                                        Menu Bar · Virtual Cursor · Watch Me
                                                        Policy · Kill Switch · Prefs
                                                               │
                                         Public macOS Frameworks Linked (0 private links in `otool -L`):
                                         Accessibility · ScreenCaptureKit · Vision · AppKit · CoreGraphics · Security
                                         (Ghost Display uses CoreGraphics' undocumented `CGVirtualDisplay*` ObjC
                                          classes via `objc_getClass`; experimental SkyLight SPIs are opt-in via `dlopen`)
```

Workspace crates in `crates/`:

| Crate | Role |
| :--- | :--- |
| `axle-core` | Pure tree model, serializer, diff, paging, fingerprints, queries, `ocr_cache`, `verify`, `prefs`, `watch`, `workflow`, and `policy` (unit + golden tests) |
| `axle-proto` | JSON-RPC 2.0 over unix socket (protocol 4), fixed paths, blocking client |
| `axle-agent` | `Axle.app` daemon: AX walk, `act`, `bg_input`, `stream_watch`, `incremental_ocr`, `ghost_display`, `ghost_pip`, `watcher`, `watch_me`, `overlay`, `menubar`, `policy`, `shutdown` |
| `axle-mcp` | MCP stdio server: 7 tools, snapshot/diff cache, QuickJS `run` sandbox, record/replay |
| `axle-cli` | `axle` CLI (`doctor`, `install`, `mode`, `overlay`, `narration`, `bg-pointer`, `quit`, `tree`, `act`, `capture`, `ocr`, `stop`, `call`) |
| `fixture-app` | Cocoa test target with known AX tree, custom-drawn canvas (`--drawn`), editor (`--editor`), and escaping fixtures (`--hostile`) |

## Install

macOS 14+ (tested on macOS 26 Apple Silicon). Requires a Rust toolchain and a local code-signing certificate named `"Axle Local Signing"` in your login keychain (or set `AXLE_SIGN_IDENTITY`). Pinning the designated requirement to bundle ID + certificate preserves Accessibility and Screen Recording grants across rebuilds.

Quick one-command install (creates the `"Axle Local Signing"` certificate if missing, builds, signs, installs LaunchAgent + Antigravity plugin, and runs `axle doctor`):

```bash
tools/install.sh
```

Or step by step:

1. Build, sign, and install `~/Applications/Axle.app`, `axle`, and `axle-mcp`:
   ```bash
   tools/build-app.sh
   ```
2. Install the LaunchAgent (starts at login; clean quit stays stopped, crash restarts automatically):
   ```bash
   target/release/axle install
   ```
3. Grant **Accessibility** and **Screen & System Audio Recording** in System Settings -> Privacy & Security (`axle request-grants`).
4. Install the native Antigravity plugin (`cp -R plugin ~/.gemini/config/plugins/axle`), or point any MCP client at `~/Library/Application Support/axle/bin/axle-mcp`.
5. Verify every check:
   ```bash
   target/release/axle doctor
   ```
   Healthy output (`v0.3.0`):
   ```text
   ok   signing identity: Axle Local Signing
   ok   app signature: /Users/<you>/Applications/Axle.app
   ok   designated requirement: pinned to bundle id + certificate (grants survive rebuilds)
   ok   LaunchAgent: com.orellius.axle.agent running, pid 9052
   ok   agent: protocol 4 version 0.3.0 pid 9052
   ok   Accessibility grant: granted
   ok   Screen Recording grant: granted
   ok   MCP server: /Users/<you>/Library/Application Support/axle/bin/axle-mcp answers: version 0.3.0, 7 tools
   ok   Antigravity plugin: axle is installed (~/.gemini/config/plugins/axle)
   ok   preferences: use_mode=background (Background Use), cursor_overlay=on, live_narration=on, smart_bg_pointer=off [/Users/<you>/Library/Application Support/axle/prefs.json]
   ok   logs: /Users/<you>/Library/Logs/axle

   axle doctor: all checks passed
   ```

## Tests

```bash
cargo test --workspace
tools/swiftbar/axle.5s.sh --self-test
```

**285 / 285 Rust tests** (`axle-agent`: 128, `axle-core`: 112 unit + 6 golden, `axle-mcp`: 28, `axle-proto`: 6, `axle-cli`: 5) and **4 / 4 SwiftBar self-tests**.

## Reference

- Changelog: [`CHANGELOG.md`](CHANGELOG.md)
- Antigravity plugin bundle: [`plugin/`](plugin/) (`plugin.json`, `mcp_config.json`, `assets/logo.svg`, `rules/AGENTS.md`, `skills/axle/SKILL.md`)
- App icons: [`assets/icon/`](assets/icon/)
- SwiftBar companion plugin: [`tools/swiftbar/`](tools/swiftbar/)
