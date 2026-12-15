#!/bin/bash
# Creates (once) the self-signed "Glide Developer" code-signing identity in a
# dedicated keychain outside the repo, and unlocks it for codesign.
set -euo pipefail
DIR="$HOME/Library/Application Support/Glide Release"
KC="$DIR/glide-signing.keychain-db"
PASSFILE="$DIR/keychain-password"
NAME="Glide Developer"
mkdir -p "$DIR"
chmod 700 "$DIR"
if [ ! -f "$PASSFILE" ]; then
  /usr/bin/openssl rand -hex 24 > "$PASSFILE"
  chmod 600 "$PASSFILE"
fi
PASS=$(cat "$PASSFILE")
if [ ! -f "$KC" ]; then
  security create-keychain -p "$PASS" "$KC"
  security set-keychain-settings "$KC"
fi
security unlock-keychain -p "$PASS" "$KC"
if ! security find-identity -p codesigning "$KC" | grep -q "$NAME"; then
  TMP=$(mktemp -d)
  trap 'rm -rf "$TMP"' EXIT
  cat > "$TMP/cert.cnf" <<CNF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $NAME
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
CNF
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -keyout "$TMP/key.pem" -out "$TMP/cert.pem" -days 7300 -config "$TMP/cert.cnf" 2>/dev/null
  /usr/bin/openssl pkcs12 -export -inkey "$TMP/key.pem" -in "$TMP/cert.pem" -out "$TMP/id.p12" -passout pass:glide -name "$NAME"
  security import "$TMP/id.p12" -k "$KC" -P glide -T /usr/bin/codesign -T /usr/bin/security >/dev/null
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$PASS" "$KC" >/dev/null
fi
# Make the keychain visible to codesign (keeps the existing search list).
if ! security list-keychains -d user | grep -q "glide-signing"; then
  # shellcheck disable=SC2046
  security list-keychains -d user -s $(security list-keychains -d user | tr -d '"') "$KC"
fi
security find-identity -p codesigning "$KC" | awk -v n="$NAME" '$0 ~ n {print $2; exit}'
