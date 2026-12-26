#!/usr/bin/env bash
set -euo pipefail

# Build skydrive, install it atomically to ~/.local/bin/skydrive, and sign it with the
# persistent local Code Signing certificate so macOS TCC grants (Screen Recording /
# Accessibility) survive rebuilds. Ad-hoc linker signing changes the identifier on every
# build and makes macOS revoke the grants, so the signed identity matters.
#
# Environment:
#   SKYDRIVE_BIN_DIR            install directory (default: ~/.local/bin)
#   SKYDRIVE_SKIP_BUILD=1       reuse target/release/skydrive
#   SKYDRIVE_SKIP_RESTART=1     do not restart a running daemon
#   RUST_CHATBOT_CODESIGN_IDENTITY  signing identity (default: Rust Chatbot Local Signing)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${SKYDRIVE_BIN_DIR:-$HOME/.local/bin}"
DEST="$BIN_DIR/skydrive"
IDENTIFIER="com.rustchatbot.skydrive"
DEFAULT_IDENTITY="Rust Chatbot Local Signing"
IDENTITY="${RUST_CHATBOT_CODESIGN_IDENTITY:-$DEFAULT_IDENTITY}"

if [ "${SKYDRIVE_SKIP_BUILD:-0}" != "1" ] || [ ! -x "$REPO_ROOT/target/release/skydrive" ]; then
    echo "Building skydrive (release)..."
    cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml" --bin skydrive
fi
SRC="$REPO_ROOT/target/release/skydrive"
[ -x "$SRC" ] || { echo "Error: release binary not found at $SRC" >&2; exit 1; }

mkdir -p "$BIN_DIR"
TMP="$DEST.new"
cp "$SRC" "$TMP"
chmod 0755 "$TMP"

if [ "$(uname -s)" = "Darwin" ] && command -v codesign >/dev/null 2>&1; then
    if security find-identity -v -p codesigning 2>/dev/null | grep -Fq "\"$IDENTITY\""; then
        codesign --force --sign "$IDENTITY" --identifier "$IDENTIFIER" --timestamp=none "$TMP" >/dev/null
        echo "Signed with '$IDENTITY' (identifier $IDENTIFIER)."
    else
        codesign --force --sign - --identifier "$IDENTIFIER" "$TMP" >/dev/null
        echo "Warning: '$IDENTITY' not found; signed ad-hoc. macOS TCC grants will reset on rebuilds." >&2
        echo "  Run scripts/setup-local-signing-cert.sh first." >&2
    fi
fi

# Atomic replace (new inode): overwriting a running signed binary in place makes macOS
# kill the path with "Code Signature Invalid".
mv -f "$TMP" "$DEST"
echo "Installed $DEST"

if [ "$(uname -s)" = "Darwin" ] && [ "${SKYDRIVE_SKIP_RESTART:-0}" != "1" ]; then
    if "$DEST" daemon status 2>/dev/null | grep -q '"running": true'; then
        "$DEST" daemon stop --final >/dev/null || true
        "$DEST" daemon start
    fi
fi
