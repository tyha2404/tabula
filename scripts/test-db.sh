#!/usr/bin/env bash
# Start/stop throwaway databases for integration tests and local development.
#
#   eval "$(scripts/test-db.sh up)"   # starts PostgreSQL (TLS on) + MySQL, exports URLs
#   scripts/test-db.sh down
#
# PostgreSQL uses Debian's self-signed "snakeoil" certificate, so sslmode=require
# works while verify-full is expected to fail.
set -euo pipefail

PG=tabula-test-pg
MY=tabula-test-mysql
PG_URL="postgres://tabula:tabula@localhost:54329/tabula"
MY_URL="mysql://tabula:tabula@localhost:33069/tabula"

running() { docker ps --format '{{.Names}}' | grep -qx "$1"; }

case "${1:-up}" in
  up)
    if ! running "$PG"; then
      docker run -d -q --rm --name "$PG" -p 54329:5432 \
        -e POSTGRES_USER=tabula -e POSTGRES_PASSWORD=tabula -e POSTGRES_DB=tabula \
        postgres:17 \
        -c ssl=on \
        -c ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem \
        -c ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key >/dev/null
    fi
    if ! running "$MY"; then
      docker run -d -q --rm --name "$MY" -p 33069:3306 \
        -e MYSQL_ROOT_PASSWORD=root -e MYSQL_DATABASE=tabula \
        -e MYSQL_USER=tabula -e MYSQL_PASSWORD=tabula \
        mysql:8.4 >/dev/null
    fi
    until docker exec "$PG" pg_isready -U tabula -d tabula >/dev/null 2>&1; do sleep 0.5; done
    until docker exec "$MY" mysql -utabula -ptabula -e 'SELECT 1' tabula >/dev/null 2>&1; do sleep 1; done
    echo "export TABULA_TEST_PG_URL=$PG_URL"
    echo "export TABULA_TEST_MYSQL_URL=$MY_URL"
    ;;
  down)
    docker rm -f "$PG" "$MY" >/dev/null 2>&1 || true
    echo "stopped"
    ;;
  *) echo "usage: $0 up|down" >&2; exit 1 ;;
esac
