# Axle SwiftBar Plugin

`axle.5s.sh` is an optional [SwiftBar](https://swiftbar.app) companion plugin for Axle. It mirrors Axle's built-in `NSStatusBar` menu bar item and stays automatically in sync with `Axle.app` via `~/Library/Application Support/axle/prefs.json`.

## Install

Make sure `Axle.app` and the `axle` CLI are built (`tools/build-app.sh` installs `axle` into `~/Library/Application Support/axle/bin/axle`), then symlink the plugin into your SwiftBar plugin directory (`~/.swiftbar`):

```bash
mkdir -p ~/.swiftbar
ln -sf "$(pwd)/tools/swiftbar/axle.5s.sh" ~/.swiftbar/axle.5s.sh
```

SwiftBar refreshes every 5 seconds (`5s` in the filename) and refreshes immediately after any menu click (`refresh=true`).

## Controls

- **Background Use / Front Use**: runs `axle mode background` / `axle mode front` (atomic write to `prefs.json`, effective immediately on the next `act` step).
- **Cursor Indicator: On / Off**: runs `axle overlay on` / `axle overlay off`.
- **Stop Action (Esc)**: runs `axle stop` (shown while `Axle.app` is running).
- **Open Policy File… / Open Logs Folder…**: opens `policy.json` (read-only by Axle outside the grant prompt) or `~/Library/Logs/axle/`.
- **Quit Axle / Start Axle**: runs `axle quit` (clean `SIGTERM` exit 0, respecting launchd `KeepAlive: { SuccessfulExit: false }`) or `open -g ~/Applications/Axle.app`.

> **Tip**: If you prefer using SwiftBar exclusively instead of Axle's built-in menu bar icon, launch `Axle.app` with `AXLE_NO_MENUBAR=1`.

## Verify (Headless)

```bash
bash -n tools/swiftbar/axle.5s.sh
tools/swiftbar/axle.5s.sh --self-test
```
