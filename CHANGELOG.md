# Changelog

All notable changes to `axle` are documented in this file.
Versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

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
