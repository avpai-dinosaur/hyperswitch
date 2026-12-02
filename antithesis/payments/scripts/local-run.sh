#!/usr/bin/env bash
# Local loop: runs the workload without faults for DURATION seconds (default 300),
# collects every container's SDK output and logs, and lists the assertions that
# would fail in a run. Set EVENTUALLY_AFTER_SECS=N to run the eventually after N
# seconds instead (the driver then exits 0).
# Usage: scripts/local-run.sh [duration_secs]   (images must be built: scripts/build.sh)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
duration=${1:-300}
out=${OUT:-$HOME/hs-local-runs/$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out"
cd "$here/config"
export COMPOSE_FILE=docker-compose.yaml:../local/docker-compose.local.yaml
export COMPOSE_PROJECT_NAME=hslocal
if [ -n "${EVENTUALLY_AFTER_SECS:-}" ]; then export EVENTUALLY_DISABLED=""; fi
docker compose down -v --remove-orphans >/dev/null 2>&1
docker compose up -d
docker compose exec -T driver /opt/antithesis/test/v1/main/first_start_workload
echo "waiting for setup complete..."
if ! timeout 900 sh -c 'until docker compose exec -T driver grep -qs antithesis_setup /tmp/sdk.jsonl; do sleep 5; done'; then
  echo "setup never completed"; docker compose logs driver | tail -40
fi
echo "setup complete; running for ${duration}s"
end=$((SECONDS + duration))
while [ $SECONDS -lt $end ]; do
  sleep 10
  if [ -n "${EVENTUALLY_AFTER_SECS:-}" ] && [ "$(docker inspect -f '{{.State.Running}}' driver 2>/dev/null)" = false ]; then
    echo "driver exited: $(docker inspect -f '{{.State.ExitCode}}' driver)"; break
  fi
done
for svc in driver processor router1 router2 drainer1 drainer2 scheduler-producer scheduler-consumer; do
  docker compose cp "$svc:/tmp/sdk.jsonl" "$out/sdk-$svc.jsonl" >/dev/null 2>&1
done
for svc in $(docker compose config --services); do
  docker compose logs --no-color "$svc" > "$out/$svc.log" 2>&1
done
docker compose ps -a > "$out/ps.txt"
# logs and SDK output are already copied out; KEEP=1 leaves the stack up for inspection
[ -n "${KEEP:-}" ] || docker compose down -v >/dev/null 2>&1
echo "output: $out"
"$here/scripts/check-assertions.sh" "$out"
