#!/usr/bin/env bash
# Local fault injection: a coarse stand-in for Antithesis's high_availability faults, for
# when runs can't be launched. Runs the workload for DURATION seconds while killing,
# stopping, pausing and disconnecting the SUT's containers one fault at a time, then lifts
# every fault and lets the driver's eventually check recovery and convergence (it exits 0).
# Faults never touch `driver` or `processor`. SEED makes the fault schedule repeatable.
# Usage: scripts/local-chaos.sh [duration_secs=600] [seed=1]   (images: scripts/build.sh)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
duration=${1:-600}
RANDOM=${2:-1}
out=${OUT:-$HOME/hs-local-runs/chaos-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out"
cd "$here/config"
export COMPOSE_FILE=docker-compose.yaml:../local/docker-compose.local.yaml
export COMPOSE_PROJECT_NAME=hslocal
export EVENTUALLY_DISABLED=""
export EVENTUALLY_AFTER_SECS=$((duration + 40))
net=hslocal_default
targets=(router1 router2 drainer1 drainer2 scheduler-producer scheduler-consumer redis postgres superposition)

docker compose down -v --remove-orphans >/dev/null 2>&1
docker compose up -d >/dev/null 2>&1
docker compose exec -T driver /opt/antithesis/test/v1/main/first_start_workload
echo "waiting for setup complete..."
timeout 900 sh -c 'until docker compose exec -T driver grep -qs antithesis_setup /tmp/sdk.jsonl; do sleep 5; done' \
  || { echo "setup never completed"; docker compose logs driver | tail -40; exit 1; }
echo "setup complete; injecting faults for ${duration}s" | tee "$out/faults.log"

rnd() { echo $(( $1 + RANDOM % ($2 - $1 + 1) )); }
end=$((SECONDS + duration))
while [ $SECONDS -lt $end ]; do
  sleep "$(rnd 2 12)"
  [ $SECONDS -ge $end ] && break
  c=${targets[$((RANDOM % ${#targets[@]}))]}
  hold=$(rnd 1 25)
  case $((RANDOM % 4)) in
    0) echo "$(date +%T) kill $c for ${hold}s" >> "$out/faults.log"
       docker kill -s KILL "$c" >/dev/null 2>&1; sleep "$hold"; docker start "$c" >/dev/null 2>&1 ;;
    1) echo "$(date +%T) stop $c for ${hold}s" >> "$out/faults.log"
       docker stop -t 3 "$c" >/dev/null 2>&1; sleep "$hold"; docker start "$c" >/dev/null 2>&1 ;;
    2) hold=$(rnd 1 8); echo "$(date +%T) pause $c for ${hold}s" >> "$out/faults.log"
       docker pause "$c" >/dev/null 2>&1; sleep "$hold"; docker unpause "$c" >/dev/null 2>&1 ;;
    3) echo "$(date +%T) partition $c for ${hold}s" >> "$out/faults.log"
       docker network disconnect "$net" "$c" >/dev/null 2>&1; sleep "$hold"
       docker network connect --alias "$c" "$net" "$c" >/dev/null 2>&1 ;;
  esac
done
# Lift every fault before the eventually runs.
for c in "${targets[@]}"; do
  docker unpause "$c" >/dev/null 2>&1
  docker network connect --alias "$c" "$net" "$c" >/dev/null 2>&1
  docker start "$c" >/dev/null 2>&1
done
echo "$(date +%T) faults lifted" >> "$out/faults.log"
echo "faults lifted; waiting for the eventually"
timeout 900 sh -c 'until [ "$(docker inspect -f "{{.State.Running}}" driver)" = false ]; do sleep 5; done'
echo "driver exit code: $(docker inspect -f '{{.State.ExitCode}}' driver)" | tee -a "$out/faults.log"
for svc in driver processor router1 router2 drainer1 drainer2 scheduler-producer scheduler-consumer; do
  docker compose cp "$svc:/tmp/sdk.jsonl" "$out/sdk-$svc.jsonl" >/dev/null 2>&1
done
for svc in $(docker compose config --services); do
  docker compose logs --no-color "$svc" > "$out/$svc.log" 2>&1
done
docker compose exec -T postgres psql -U db_user -d hyperswitch_db -At \
  -c "select name, status, count(*) from process_tracker group by 1,2 order by 1,2;" > "$out/process_tracker.txt" 2>&1
curl -s "http://$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' processor):8090/test/audit" \
  > "$out/processor-audit.json" 2>/dev/null
docker compose down -v >/dev/null 2>&1
echo "output: $out"
"$here/scripts/check-assertions.sh" "$out"
