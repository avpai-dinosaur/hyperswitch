#!/bin/bash
# Starts the embedded Postgres (already seeded) and the Superposition app.
service postgresql start
until pg_isready -q -h localhost -p 5432; do sleep 1; done
export API_HOSTNAME=${API_HOSTNAME:-http://superposition:8080}
exec /app/superposition
