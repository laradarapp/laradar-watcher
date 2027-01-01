#!/usr/bin/env bash
# Makes the certificates beside this script, for about 100 years. They are for the tests only. Nothing trusts them, and
# the keys of the authorities are not kept. Needs OpenSSL 3 or later.
set -euo pipefail
cd "$(dirname "$0")"
keys="$(mktemp -d)"
trap 'rm -rf "$keys"' EXIT
days=36500

# authority <name> <subject>: an authority with a key of its own.
authority() {
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days "$days" \
        -keyout "$keys/$1.key" -out "$1.pem" -subj "$2" \
        -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign
}

authority authority "/CN=Laradar test authority"
authority same-name-authority "/CN=Laradar test authority"
authority other-authority "/CN=Another Laradar test authority"

openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout "$keys/server.key" -out "$keys/server.csr" -subj "/CN=Laradar test server"
cat >"$keys/server.ext" <<'EXTENSIONS'
basicConstraints=critical,CA:FALSE
subjectAltName=DNS:laradar.invalid,DNS:localhost,IP:127.0.0.1
extendedKeyUsage=serverAuth
EXTENSIONS
openssl x509 -req -in "$keys/server.csr" -CA authority.pem -CAkey "$keys/authority.key" -days "$days" \
    -extfile "$keys/server.ext" -out server.pem
{
    echo "For the tests of laradar-watcher only. This key protects nothing."
    cat "$keys/server.key"
} >test-only-server.key
