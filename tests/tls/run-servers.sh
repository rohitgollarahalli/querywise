#!/usr/bin/env bash
# Starts a PostgreSQL 16 and a MySQL 8.4 that serve TLS with a certificate
# from gen-certs.sh, for the tests in tests/tls_db_test.rs. Needs Docker.
#
#   tests/tls/run-servers.sh DIR      # DIR gets the certificates
#   QW_TEST_TLS_DIR=DIR \
#   QW_TEST_POSTGRES_TLS_URL=postgres://postgres:tlstestpassword@localhost:5433/querywise \
#   QW_TEST_MYSQL_TLS_URL=mysql://root:tlstestpassword@localhost:3307/querywise \
#     cargo test --test tls_db_test
#   docker rm -f qw-tls-pg qw-tls-mysql   # when done
#
# Ports 5433 and 3307, so they do not clash with compose.yaml (5432, 3306).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
dir=$(mkdir -p "${1:?usage: run-servers.sh DIR}" && cd "$1" && pwd)
"$here/gen-certs.sh" "$dir"

docker rm -f qw-tls-pg qw-tls-mysql >/dev/null 2>&1 || true

# PostgreSQL refuses a key that is not owned by its own user and mode 0600, so
# the container copies it into place first.
docker run -d --name qw-tls-pg \
  -e POSTGRES_PASSWORD=tlstestpassword -e POSTGRES_DB=querywise \
  -v "$dir:/certs:ro" -p 127.0.0.1:5433:5432 \
  --entrypoint bash postgres:16 -c '
    set -e
    install -m 600 -o postgres -g postgres /certs/server.key /var/lib/postgresql/server.key
    install -m 644 -o postgres -g postgres /certs/server.pem /var/lib/postgresql/server.pem
    exec docker-entrypoint.sh postgres -c ssl=on \
      -c ssl_cert_file=/var/lib/postgresql/server.pem \
      -c ssl_key_file=/var/lib/postgresql/server.key'

docker run -d --name qw-tls-mysql \
  -e MYSQL_ROOT_PASSWORD=tlstestpassword -e MYSQL_DATABASE=querywise \
  -v "$dir:/certs:ro" -p 127.0.0.1:3307:3306 \
  mysql:8.4 --ssl-ca=/certs/ca.pem --ssl-cert=/certs/server.pem --ssl-key=/certs/server.key

echo "waiting for the servers..."
for _ in $(seq 1 60); do
  if docker exec qw-tls-pg pg_isready -h 127.0.0.1 -U postgres -d querywise >/dev/null 2>&1 \
    && docker exec qw-tls-mysql mysqladmin ping -h 127.0.0.1 -uroot -ptlstestpassword >/dev/null 2>&1; then
    # The postgres image restarts once after its init scripts; wait that out.
    sleep 3
    docker exec qw-tls-pg pg_isready -h 127.0.0.1 -U postgres -d querywise >/dev/null 2>&1 && exit 0
  fi
  sleep 2
done
docker logs qw-tls-pg 2>&1 | tail -20
docker logs qw-tls-mysql 2>&1 | tail -20
echo "servers did not become ready" >&2
exit 1
