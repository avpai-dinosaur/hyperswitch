#!/usr/bin/env bash
# Builds every image the workload's docker-compose.yaml uses.
#
# The SUT image builds from a staging copy of the repository ($STAGE) with
# sut/antithesis.patch applied. It is synced by checksum, so files whose content
# didn't change keep their mtimes and cargo (which judges freshness by mtime)
# recompiles only the crates that changed.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)   # antithesis/payments
repo=$(cd "$here/../.." && pwd)
STAGE=${STAGE:-$HOME/.cache/hyperswitch-antithesis-stage}
python3 -I "$here/scripts/gen-sut-config.py" "$repo"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rsync -a --exclude .git --exclude target --exclude 'antithesis/payments/driver/target' "$repo/" "$tmp/src/"
(cd "$tmp/src" && patch -s -p1 < antithesis/payments/sut/antithesis.patch)
mkdir -p "$STAGE"
rsync -rlc --delete "$tmp/src/" "$STAGE/"

docker build -f "$STAGE/antithesis/payments/sut/Dockerfile" -t hyperswitch-sut:latest "$STAGE"
docker build -f "$here/postgres/Dockerfile" -t hyperswitch-postgres:latest "$repo"
docker build -f "$here/superposition/Dockerfile" -t hyperswitch-superposition:latest "$repo"
docker build -f "$here/driver/Dockerfile" --target driver -t hyperswitch-driver:latest "$here"
docker build -f "$here/driver/Dockerfile" --target processor -t hyperswitch-processor:latest "$here"
docker pull -q redis:7.4-bookworm && docker tag redis:7.4-bookworm hyperswitch-redis:latest
