# syntax=docker/dockerfile:1.7
# Postgres with Hyperswitch's v1 schema already migrated, so setup doesn't run
# 500+ migrations. Build context: the repository root.
FROM postgres:17-trixie
ENV PGDATA=/pgdata \
    POSTGRES_USER=db_user \
    POSTGRES_PASSWORD=db_pass \
    POSTGRES_DB=hyperswitch_db
COPY migrations /migrations
COPY .github/data/payment_callback_config.sql /payment_callback_config.sql
COPY --chmod=755 antithesis/payments/postgres/migrate.sh /usr/local/bin/migrate.sh
RUN /usr/local/bin/migrate.sh && rm -rf /migrations
CMD ["postgres", "-c", "max_connections=400", "-c", "fsync=on", "-c", "synchronous_commit=on", "-c", "tcp_keepalives_idle=30", "-c", "tcp_keepalives_interval=10", "-c", "tcp_keepalives_count=3"]
