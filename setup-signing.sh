#!/usr/bin/env bash
# ONE-TIME: create a stable self-signed code-signing identity "Clipsync Self-Signed"
# so macOS permission grants (TCC / Local Network / Login-item background allow — all
# keyed on the code identity) SURVIVE rebuilds. Ad-hoc signing ("-") gives a NEW code
# identity (cdhash) every build, so macOS forgets the grant and re-prompts every update.
#
# Run it in YOUR shell so the keychain password prompt works:
#     ! bash ~/Projects/active/clipsync/setup-signing.sh
#
# Uses the SYSTEM openssl (LibreSSL at /usr/bin/openssl) so the produced .p12 is the
# legacy format `security import` accepts. Idempotent: re-run any time to re-sign.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
IDENTITY="Clipsync Self-Signed"
BUNDLE_ID="com.clipsync.app"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
APP_DIST="$ROOT/dist/Clipsync.app"
APP_INSTALLED="/Applications/Clipsync.app"
CERTDIR="$ROOT/scratch/signing"
OPENSSL="/usr/bin/openssl"
mkdir -p "$CERTDIR"

if security find-identity -p codesigning | grep -q "$IDENTITY"; then   # no -v: self-signed cert is untrusted → hidden by -v
    echo "==> identity '$IDENTITY' already in keychain — skipping creation"
else
    echo "==> creating self-signed code-signing cert '$IDENTITY'"
    TMP="$(mktemp -d)"
    cat > "$TMP/openssl.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = $IDENTITY
[v3]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
    "$OPENSSL" req -x509 -newkey rsa:2048 -nodes -days 3650 \
        -keyout "$TMP/key.pem" -out "$TMP/cert.pem" -config "$TMP/openssl.cnf"
    "$OPENSSL" pkcs12 -export -inkey "$TMP/key.pem" -in "$TMP/cert.pem" \
        -name "$IDENTITY" -out "$CERTDIR/clipsync.p12" -passout pass:clipsync
    security import "$CERTDIR/clipsync.p12" -k "$KEYCHAIN" -P clipsync -T /usr/bin/codesign -A
    rm -rf "$TMP"

    echo "==> authorizing codesign to use the key (needs your macOS login/keychain password)"
    read -rsp "macOS login (keychain) password: " PW; echo
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$PW" "$KEYCHAIN" >/dev/null
    unset PW
    echo "    p12 backup: $CERTDIR/clipsync.p12  (pass: clipsync)"
fi

signed_any=0
for APP in "$APP_DIST" "$APP_INSTALLED"; do
    [ -d "$APP" ] || continue
    echo "==> re-signing $APP with '$IDENTITY'"
    codesign --force --deep --sign "$IDENTITY" "$APP"
    codesign --verify --strict "$APP"
    signed_any=1
done

if [ "$signed_any" = 0 ]; then
    echo "!! neither $APP_DIST nor $APP_INSTALLED found — run ./build_macos_app.sh first, then re-run this."
    exit 1
fi

echo "==> resetting ALL of Clipsync's permission grants for a clean re-grant under the new identity"
tccutil reset All "$BUNDLE_ID" || true
echo
echo "DONE. Now:  open \"$APP_INSTALLED\"  → grant any permission it asks for → relaunch once."
echo "From here rebuilds keep the grant (build_macos_app.sh auto-uses this identity)."
codesign -dvv "$APP_INSTALLED" 2>&1 | grep -E "Authority|Signature" | head -2
