#!/usr/bin/env bash
# Makes the throwaway certificates the TLS tests use. Nothing here is a real
# secret and nothing is committed: run it, point the tests at the output.
#
#   tests/tls/gen-certs.sh DIR
#
# Writes to DIR:
#   ca.pem / ca.key              the CA the servers' certificates chain to
#   other-ca.pem                 an unrelated CA (the "wrong CA" for failure tests)
#   server.pem / server.key      signed by ca.pem, SAN = localhost, 127.0.0.1
#   badname.pem / badname.key    signed by ca.pem, SAN = db.invalid only
set -euo pipefail

dir=${1:?usage: gen-certs.sh DIR}
mkdir -p "$dir"
cd "$dir"

new_ca() { # name
  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout "$1.key" -out "$1.pem" -subj "/CN=QueryWise test $1" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
}

new_leaf() { # name cn san
  openssl req -newkey rsa:2048 -nodes -keyout "$1.key" -out "$1.csr" \
    -subj "/CN=$2" 2>/dev/null
  printf 'subjectAltName=%s\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' "$3" >"$1.ext"
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial \
    -days 3650 -extfile "$1.ext" -out "$1.pem" 2>/dev/null
  rm -f "$1.csr" "$1.ext"
}

new_ca ca
new_ca other-ca
new_leaf server localhost 'DNS:localhost,IP:127.0.0.1'
new_leaf badname db.invalid 'DNS:db.invalid'
rm -f ca.srl
# The servers run as other users inside their containers and must be able to
# read the key. These keys protect nothing.
chmod 644 ./*.key ./*.pem
