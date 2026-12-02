#!/bin/bash
# Initialise $PGDATA and apply every v1 migration's up.sql in order, at image build time.
set -euo pipefail
mkdir -p "$PGDATA" && chown postgres:postgres "$PGDATA" && chmod 700 "$PGDATA"
echo "$POSTGRES_PASSWORD" > /tmp/pw
gosu postgres initdb -D "$PGDATA" -U "$POSTGRES_USER" --pwfile=/tmp/pw --auth-local=trust --auth-host=scram-sha-256 >/dev/null
rm /tmp/pw
echo "host all all all scram-sha-256" >> "$PGDATA/pg_hba.conf"
echo "listen_addresses = '*'" >> "$PGDATA/postgresql.conf"
gosu postgres pg_ctl -D "$PGDATA" -w -o "-c listen_addresses=''" start >/dev/null
psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d postgres -c "CREATE DATABASE $POSTGRES_DB" >/dev/null
n=0
for dir in $(ls -1 /migrations | sort); do
  [ -f "/migrations/$dir/up.sql" ] || continue
  psql -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -f "/migrations/$dir/up.sql" >/dev/null \
    || { echo "migration $dir failed"; exit 1; }
  n=$((n+1))
done
echo "applied $n migrations"
# Required at router startup; upstream CI seeds it the same way.
psql -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -f /payment_callback_config.sql
gosu postgres pg_ctl -D "$PGDATA" -w stop >/dev/null
