#!/usr/bin/env bash
# Creates a self-signed code-signing identity for niox.app in the login
# keychain (or the keychain given), and prints its SHA-1 for
# NIOX_SIGN_IDENTITY:
#
#   tools/dev/mac-signing-identity.sh [KEYCHAIN]
#   NIOX_SIGN_IDENTITY=<sha-1> ./build.sh mac
#
# macOS ties the Accessibility and Local Network grants to the app's
# designated requirement: for this identity, its bundle id and this
# certificate. Builds signed with it keep the grants across upgrades, so
# keep the identity (export it from Keychain Access to build elsewhere).
# The certificate needn't be trusted: codesign signs with it anyway, and
# macOS checks the requirement, not a chain, so nothing needs admin
# rights or a change to trust settings.
set -euo pipefail

name="niox local signing"
keychain=${1:-$HOME/Library/Keychains/login.keychain-db}

if security find-certificate -c "$name" "$keychain" >/dev/null 2>&1; then
    echo "\"$name\" is already in $keychain:" >&2
    security find-identity -p codesigning "$keychain" | grep "\"$name\"" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cat >"$work/cert.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $name
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
# macOS's own openssl (LibreSSL) writes a PKCS#12 that `security` can
# import; OpenSSL 3's default encryption isn't one.
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -config "$work/cert.cnf" -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
pass=$(/usr/bin/openssl rand -hex 16)
/usr/bin/openssl pkcs12 -export -inkey "$work/key.pem" -in "$work/cert.pem" \
    -name "$name" -passout "pass:$pass" -out "$work/id.p12"
# -T lets codesign use the key without asking each time.
security import "$work/id.p12" -k "$keychain" -P "$pass" -T /usr/bin/codesign >/dev/null

sha1=$(/usr/bin/openssl x509 -in "$work/cert.pem" -noout -fingerprint -sha1 |
    sed 's/.*=//; s/://g')
echo "created \"$name\" in $keychain"
echo "NIOX_SIGN_IDENTITY=$sha1"
