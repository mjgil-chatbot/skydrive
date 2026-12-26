#!/usr/bin/env bash
set -euo pipefail

# Ensure a persistent self-signed local Code Signing certificate exists in the login
# keychain so macOS TCC grants (Screen Recording / Accessibility) survive skydrive
# rebuilds. Uses the same identity as rust-chatbot-launcher so one certificate covers
# both apps; reuses the launcher's script when RUST_CHATBOT_LAUNCHER_SETUP_SCRIPT points to it.
CERT_NAME="${RUST_CHATBOT_CODESIGN_IDENTITY:-Rust Chatbot Local Signing}"
LAUNCHER_SCRIPT="${RUST_CHATBOT_LAUNCHER_SETUP_SCRIPT:-}"

if [ "$(uname -s)" != "Darwin" ]; then
    echo "Error: local macOS code-signing setup is supported on Darwin only." >&2
    exit 1
fi

if [ -n "$LAUNCHER_SCRIPT" ] && [ -f "$LAUNCHER_SCRIPT" ]; then
    exec bash "$LAUNCHER_SCRIPT"
fi

KEYCHAIN="${HOME}/Library/Keychains/login.keychain-db"
if security find-identity -v -p codesigning "$KEYCHAIN" 2>/dev/null | grep -Fq "\"$CERT_NAME\""; then
    echo "Valid code-signing identity already exists: $CERT_NAME"
    exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
OPENSSL_CFG="$TMP_DIR/openssl.cnf"
KEY_PEM="$TMP_DIR/key.pem"
CERT_PEM="$TMP_DIR/cert.pem"
P12_FILE="$TMP_DIR/cert.p12"
P12_PASS="$(openssl rand -hex 24)"

cat > "$OPENSSL_CFG" <<CFG
[req]
distinguished_name = dn
x509_extensions = v3_ext
prompt = no

[dn]
CN = $CERT_NAME

[v3_ext]
basicConstraints = critical, CA:true
keyUsage = critical, digitalSignature, keyCertSign
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
CFG

openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$KEY_PEM" -out "$CERT_PEM" \
    -days 3650 -config "$OPENSSL_CFG" >/dev/null 2>&1
openssl pkcs12 -export -legacy \
    -inkey "$KEY_PEM" -in "$CERT_PEM" \
    -out "$P12_FILE" -passout "pass:$P12_PASS" >/dev/null 2>&1 \
    || openssl pkcs12 -export \
    -inkey "$KEY_PEM" -in "$CERT_PEM" \
    -out "$P12_FILE" -passout "pass:$P12_PASS" >/dev/null 2>&1

security import "$P12_FILE" -k "$KEYCHAIN" -P "$P12_PASS" -T /usr/bin/codesign >/dev/null
echo "Imported certificate '$CERT_NAME' into $KEYCHAIN."
if security add-trusted-cert -d -r trustRoot -k "$KEYCHAIN" "$CERT_PEM" 2>/dev/null; then
    echo "Trusted '$CERT_NAME' for code signing."
else
    echo "Next step (user authorization required):"
    echo "  Open Keychain Access -> login -> Certificates -> '$CERT_NAME'"
    echo "  Set Trust -> Code Signing -> 'Always Trust' (or re-run this script in Terminal)."
    exit 2
fi
