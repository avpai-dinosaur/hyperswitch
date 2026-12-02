#!/usr/bin/env bash
# Builds, validates and launches the workload on Antithesis.
# Usage: scripts/launch.sh <max_compute_hours> "<description>"
# Check the task's compute budget before running this.
# --source is required for now: without it snouty sends antithesis.is_ephemeral as a string,
# which the tenant's parameter type checking rejects ("Request validation failed").
set -euo pipefail
hours=${1:?usage: launch.sh <max_compute_hours> <description>}
desc=${2:?usage: launch.sh <max_compute_hours> <description>}
here=$(cd "$(dirname "$0")/.." && pwd)
repo=$(cd "$here/../.." && pwd)
"$here/scripts/build.sh"
snouty validate "$here/config" --timeout 10m
sut_commit=$(git -C "$repo" merge-base HEAD origin/main 2>/dev/null || git -C "$repo" rev-parse HEAD)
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
  --param attrs.workload_commit="$(git -C "$repo" rev-parse HEAD)"
