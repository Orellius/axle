#!/usr/bin/env bash
# One-command local installer for Axle on macOS:
#   1. Ensures a local code-signing identity ("Axle Local Signing") exists in the login keychain
#   2. Builds and signs Axle.app, axle, and axle-mcp (tools/build-app.sh)
#   3. Installs the LaunchAgent (com.orellius.axle.agent)
#   4. Installs the native Antigravity plugin if ~/.gemini/config/plugins exists
#   5. Runs `axle doctor` and prompts for Accessibility / Screen Recording grants if missing

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IDENTITY="${AXLE_SIGN_IDENTITY:-Axle Local Signing}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: Axle runs on macOS only." >&2
  exit 1
fi

for cmd in cargo codesign security openssl; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: missing required tool '$cmd'. Install Xcode Command Line Tools and Rust (https://rustup.rs)." >&2
    exit 1
  fi
done

ensure_signing_identity() {
  if security find-identity -v -p codesigning "$KEYCHAIN" 2>/dev/null | grep -Fq "\"$IDENTITY\""; then
    echo "ok   signing identity '$IDENTITY' already present in login keychain"
    return 0
  fi

  echo "info creating local code-signing certificate '$IDENTITY' in login keychain..."
  local tmpdir
  tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/axle-cert.XXXXXX")"
  trap 'rm -rf "$tmpdir"' RETURN

  cat >"$tmpdir/cert.cfg" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = dn
x509_extensions    = codesign
prompt             = no

[ dn ]
CN = $IDENTITY

[ codesign ]
keyUsage         = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF

  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$tmpdir/key.pem" \
    -out "$tmpdir/cert.pem" \
    -days 3650 \
    -config "$tmpdir/cert.cfg" >/dev/null 2>&1

  openssl pkcs12 -export -legacy \
    -inkey "$tmpdir/key.pem" \
    -in "$tmpdir/cert.pem" \
    -out "$tmpdir/id.p12" \
    -passout pass:axle >/dev/null 2>&1

  security import "$tmpdir/id.p12" -k "$KEYCHAIN" -P axle -T /usr/bin/codesign >/dev/null
  security add-trusted-cert -d -r trustRoot -p codeSign -k "$KEYCHAIN" "$tmpdir/cert.pem" >/dev/null
  echo "ok   created and trusted '$IDENTITY'"
}

echo "==> Installing Axle from $ROOT"
ensure_signing_identity

echo "==> Building and signing Axle.app, axle, and axle-mcp"
"$ROOT/tools/build-app.sh" --restart

echo "==> Installing LaunchAgent"
"$ROOT/target/release/axle" install

AGY_PLUGINS_DIR="$HOME/.gemini/config/plugins"
if [[ -d "$AGY_PLUGINS_DIR" ]]; then
  echo "==> Installing Antigravity plugin to $AGY_PLUGINS_DIR/axle"
  rm -rf "$AGY_PLUGINS_DIR/axle"
  cp -R "$ROOT/plugin" "$AGY_PLUGINS_DIR/axle"
fi

echo "==> Verifying installation with axle doctor"
if ! "$ROOT/target/release/axle" doctor; then
  echo ""
  echo "Note: if Accessibility or Screen Recording is not granted yet, run:"
  echo "  $ROOT/target/release/axle request-grants"
fi
