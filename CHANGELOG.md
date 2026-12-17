# Changelog

All notable changes to `axle` are documented in this file.
Versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **Visual Diff (`axle-core::visual_diff`, `axle visual-diff`, MCP `state mode=visual_diff`)**: Pure-Rust PNG pixel comparison with configurable per-channel noise threshold, tight clustered `changed_boxes`, optional annotated diff PNG output (contained to temp dir in MCP), and graceful dimension-mismatch reporting.
- **Zero-Space Ghost Window Filtering (`apps.rs`, `skylight.rs`, `ax.rs`)**: Skip off-screen windows of visible non-denied apps confirmed non-minimized (via a single lazy 0.2s AX pass) and attached to zero macOS Spaces via dynamically loaded `SLSCopySpacesForWindows` (failing open when symbols or AX are unavailable). Added `apps_without_ax()` so the Menu Bar submenu never performs blocking AX IPC on the AppKit main thread.
- **Occluded Chromium/Electron Compositor Wake (`capture.rs`, `bg_input/engine.rs`)**: Send a single non-activating `MouseMoved` at `(1, 1)` (without `WindowKeyScope` or `ActivationLease`) on the first one-shot capture attempt when a Chromium/Electron window is occluded, non-frontmost, `Mode::Click`/`Full`, and allowed by `ExecutionPolicy`, `experimental_skylight_enabled`, `smart_bg_pointer`, `can_post_mouse`, and pause/stop flags.

### Changed
- **Visible-Row Table Traversal (`ax.rs`)**: Use `AXVisibleRows` (preserving `AXHeader` and reporting `truncated` when off-screen children are omitted) for `AXTable` and `AXOutline` without retaining the full `AXChildren` list.
- **macOS Release Profile & Deployment Target (`.cargo/config.toml`, `Cargo.toml`)**: Set `MACOSX_DEPLOYMENT_TARGET = "13.0"` for kernel page-in linking and enabled `lto = "thin"` and `strip = true` in `[profile.release]`.

## 0.4.0 (2026-12-12)

### Added
- **Kernel-Attested IPC Peer Auth & Isolation (`peer_auth.rs`, `policy.rs`)**: Unix domain socket now verifies connecting binaries via `LOCAL_PEERTOKEN` + `SecCodeCopyGuestWithAttributes` plus a per-session 256-bit `session.cap` token, `StrictBackground` allowlist, monotonic epochs, and integrity contract.
- **Destructive Hardlock (`policy.rs`, `act/`)**: Blocks destructive actions and unsafe background pointer routing inside `Axle.app`.
- **Async `wait_ms` Jobs & MCP Tasks `2025-11-25` (`axle-mcp/src/jobs.rs`)**: Long-running waits promote cleanly to background jobs with Unix-socket wakeup.
- **Headless macOS VM Gate Runner (`tools/axle-runner.sh`)**: `tart`-based isolated macOS VM test runner and adversarial fault-injection suite.
- **Open-Source Release & Fast Prebuilt Installer**: Licensed under GNU AGPL-3.0 (`LICENSE`), added `SECURITY.md`, `server.json` (Official MCP Registry), GitHub Actions macOS CI + automated ARM64 Release workflow, and `tools/install-release.sh` (no Rust toolchain required).

### Changed
- Replaced the Screen Edge Glow and floating Activity Pill with compact topbar status narration (`menubar.rs`, `overlay.rs`) and refactored workspace monoliths into focused modules.
- Renamed plugin MCP server key to `ui` (`axle_ui`) and enforced `cargo clippy --workspace --all-targets -- -D warnings` + `rustfmt`.

## 0.3.0 (2026-12-07)

### Added
- **Screen Edge Glow & Visual Takeover Overlay (`overlay.rs`, `prefs.rs`, `menubar.rs`)**: Click-through `NSWindowSharingNone` soft inner edge-glow vignette over `visibleFrame` with Flash-In and smooth breathing pulse, upgraded `520x38` top-center Activity Strip, Front-only Target Window Halo, `screen_glow` preference (`prefs.json` + `AXLE_SCREEN_GLOW`), and a `"Screen Edge Glow"` Menu Bar toggle.
- **Relative OCR Anchors (`drawn.rs`, `axle-proto`, `axle-mcp`)**: Added `next_column` (targets the nearest OCR cell to the right on the same row) and `right_of` (filters OCR matches to the same row right of an anchor label) for property grids and custom-drawn panels.
- **Watch Me Recording Discovery (`record.rs`, `axle-mcp`)**: Added `run {list: true, app?}` to discover saved replays and Watch Me recordings with app filtering and parameter metadata.
- **Cross-Window / Cross-App Drag & Drop (`act.rs`, `axle-proto`, `axle-mcp`)**: Added optional `to_app` and `to_window` fields on `drag` steps so the drop target resolves directly on a destination window with policy enforcement.
- **One-Command Installer (`tools/install.sh`)**: Automates local `"Axle Local Signing"` certificate setup, release build and signing, LaunchAgent install, Antigravity plugin install, and `axle doctor` verification.

### Changed
- **Faster Batched Execution & Idempotent Verification (`act.rs`, `verify.rs`)**: Tightened inter-step settle timing for synchronous AX steps, skipped redundant intermediate full-tree AX walks when `AXObserver` already confirmed events, and treated already-active `AXRadioButton` / `AXSegment` presses as intentional no-ops (`confirmed`).
- **Fast-First Vision OCR (`drawn.rs`)**: Custom-UI text targeting now runs `VNRequestTextRecognitionLevelFast` first and falls back automatically to `accurate` only when no exact match is found.

## 0.2.0 (2026-12-04)

Native Rust macOS accessibility-first automation agent (`Axle.app`), MCP server (`axle-mcp`, 7 tools), CLI (`axle`), native Antigravity plugin (`plugin/`), Menu Bar controller, and Virtual Cursor overlay.

### Added
- **Background Input & Real-User Protection (`crates/axle-agent/src/bg_input.rs`)**: Runtime-loaded (`dlopen`/`dlsym`, zero private framework links) background keyboard and signed pointer delivery, `WindowKeyScope`, re-entrant `ActivationLease`, real-user HID `UserIdleGuard` with synthetic event tagging, and opt-in `Smart Background Pointer` routing.
- **Lazy `SCStream` Watcher, Incremental Vision OCR, and Ghost Display (`stream_watch.rs`, `incremental_ocr.rs`, `ocr_cache.rs`, `ghost_display.rs`, `ghost_pip.rs`)**: On-demand per-window dirty-rect streaming with 15 s idle teardown, box-union incremental OCR cache, runtime-looked-up `CGVirtualDisplay` off-screen isolation, and a live `NSWindowSharingNone` Picture-in-Picture Ghost Display preview panel.
- **Deterministic Step Verification (`verify.rs`)**: Post-step `confirmed` / `unverified` / `suspected_noop` outcomes with actionable `hint` and `next_call` metadata.
- **Native macOS Menu Bar, Virtual Cursor Overlay, and Interactive Controls (`menubar.rs`, `menubar_hooks.rs`, `overlay.rs`, `prefs.rs`, `watcher.rs`, `watch_me.rs`, `workflow.rs`, `tools/swiftbar/axle.5s.sh`)**: Native `NSStatusBar` `Swiss AX` monogram with persistent `Background Use` / `Front Use` switcher, live step narration, `Pause` / `Resume` takeover, per-app `Apps & Trust` menu, reactive zero-token `wait_for_change` watchers, passive semantic `Watch Me` workflow recorder (with secret and `AXSecureTextField` redaction), clean `Quit Axle` (`SIGTERM` / exit 0), and a click-through `NSWindowSharingNone` Virtual Cursor overlay.
- **Native Antigravity Plugin (`plugin/`) & `Swiss AX` Brand Identity (`assets/icon/`)**: Complete Antigravity plugin bundle (`plugin.json`, `mcp_config.json`, `assets/logo.svg`, `rules/AGENTS.md`, `skills/axle/SKILL.md`), `Axle.icns`, transparent PNGs (`16` to `1024 px`), vector `axle.svg`, and monochrome Menu Bar template icon.

### Changed
- Added `HARD_DENY` self-protection for Antigravity (`com.google.antigravity`) and native Antigravity plugin detection in `axle doctor`.
- Optimized hot paths across `axle-core`, `axle-mcp`, and `axle-agent` (removed deep `Snapshot::clone()` copies, cached `@2x` overlay sprites, hoisted CoreFoundation dictionary keys in `window_list()`, cached display bounds).

### Fixed
- Resolved macOS 26 `UserIdleGuard` self-poisoning from Axle's own synthetic events, `SCStream` concurrent/back-to-back capture contention, incremental OCR mid-line cropping, default window ordering on hostile titles, and fast-batch cursor pulse fade-out races.
