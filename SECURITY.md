# Security Policy

## Scope

Axle is a local macOS automation agent that holds Accessibility and Screen Recording permissions. Security issues of highest priority include:

- Bypassing `HARD_DENY` protections (password managers, `AXSecureTextField`, Keychain Access, System Settings, privacy prompts)
- Bypassing `peer_auth` (`LOCAL_PEERTOKEN` / `SecCodeCopyGuestWithAttributes` / `session.cap`) on the Unix domain socket
- Escaping `<ui-data>` prompt-injection boundaries or the QuickJS `run` sandbox
- Bypassing the Destructive Hardlock or human-only grant prompt
- Leaking typed/pasted payloads or passwords into logs, overlays, or recordings

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately through **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab). Include:

1. A clear description of the vulnerability and affected component (`axle-agent`, `axle-mcp`, `axle-core`, `axle-cli`).
2. Minimal reproduction steps or a failing test case.
3. Your macOS version and Axle version (`axle doctor`).

We will acknowledge reports and coordinate a fix before public disclosure.
