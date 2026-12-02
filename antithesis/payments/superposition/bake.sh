#!/bin/bash
# Image build time: initialise Superposition's embedded Postgres and seed it.
set -euo pipefail
cd /app
service postgresql restart
until pg_isready -q -h localhost -p 5432; do sleep 1; done
echo "CREATE DATABASE config; ALTER USER postgres WITH PASSWORD 'docker';" | psql -q -U postgres
PGPASSWORD=docker psql -q --username=postgres -h localhost config < /app/db_init.sql >/dev/null
API_HOSTNAME=http://localhost:8080 /app/superposition >/tmp/app.log 2>&1 &
app=$!
for i in $(seq 1 120); do curl -sf localhost:8080/health >/dev/null && break; kill -0 "$app" || { cat /tmp/app.log; exit 1; }; sleep 1; done
SUPERPOSITION_URL=http://localhost:8080 SEED_FILE=/seed/superposition_seed.toml WORKSPACE_ID=dev ORG_ID=localorg \
  bash /seed/seed.sh 2>&1 | tr '\r' '\n' | grep -v '%' | tail -5
kill "$app"; wait "$app" || true
service postgresql stop
