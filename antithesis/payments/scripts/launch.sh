#!/usr/bin/env bash
# Builds, validates and launches the workload on Antithesis.
# Usage: scripts/launch.sh <max_compute_hours> "<description>"
# Check the task's compute budget before running this.
#
# Workaround (2026-12-02): the tenant now type-checks launch params, but snouty 0.11.0 sends
# every param as a JSON string, so a request with `antithesis.max_compute_hours` (or
# `antithesis.is_ephemeral`, sent when there's no --source) is rejected with
# "Request validation failed". snouty still builds and pushes every image and the config
# image first, and prints the params it sent; when the API rejects them, this script resends
# exactly those params to the launch API with max_compute_hours as a number (and
# is_ephemeral as a boolean, if present).
set -euo pipefail
hours=${1:?usage: launch.sh <max_compute_hours> <description>}
desc=${2:?usage: launch.sh <max_compute_hours> <description>}
here=$(cd "$(dirname "$0")/.." && pwd)
repo=$(cd "$here/../.." && pwd)
"$here/scripts/build.sh"
snouty validate "$here/config" --timeout 10m
sut_commit=$(git -C "$repo" merge-base HEAD origin/main 2>/dev/null || git -C "$repo" rev-parse HEAD)
out=$(mktemp)
set +e
snouty launch --launcher basic_test --config "$here/config" \
  --test-name hyperswitch-payments \
  --source hyperswitch \
  --description "$desc" \
  --max-compute-hours "$hours" \
  --fault-tolerance high_availability \
  --fault-exclusions '^(driver|processor)$' \
  --param attrs.plugin_version=0.2.4 \
  --param attrs.workload=payments \
  --param attrs.sut_commit="$sut_commit" \
  --param attrs.workload_commit="$(git -C "$repo" rev-parse HEAD)" 2>&1 | tee "$out"
status=${PIPESTATUS[0]}
set -e
if [ "$status" -eq 0 ]; then
  rm -f "$out"
  exit 0
fi
if ! grep -q "rejected the request" "$out"; then
  echo "launch failed before reaching the API; see above" >&2
  exit "$status"
fi

echo "snouty's request was rejected; resending its params with typed values" >&2
params=$(sed -n '/^Requesting Antithesis test run with params:/,/^}$/p' "$out" | sed 1d)
body=$(printf '%s\n' "$params" | jq '{params: (
    .["antithesis.max_compute_hours"] |= tonumber
    | if has("antithesis.is_ephemeral") then .["antithesis.is_ephemeral"] |= (. == "true") else . end
  )}')
printf '%s\n' "$body" | jq -c '.params | {test: .["antithesis.test_name"], max_compute_hours: .["antithesis.max_compute_hours"], config: .["antithesis.config_image"]}' >&2
base=$(snouty settings show | awk '$1 == "base_url" {print $2}')
curl -sS --fail-with-body -X POST "${base%/}/api/v1/launch/basic_test" \
  -H "Authorization: Bearer ${ANTITHESIS_API_KEY:?ANTITHESIS_API_KEY not set}" \
  -H "api-version: 1.0.0" \
  -H "Content-Type: application/json" \
  --data "$body"
echo
rm -f "$out"
