#!/usr/bin/env bash
# Lists the assertions in a local run's sdk-*.jsonl files that would fail in an
# Antithesis run, and a hit count for every assertion.
set -euo pipefail
dir=${1:?usage: check-assertions.sh <local-run-dir>}
cat "$dir"/sdk-*.jsonl 2>/dev/null > "$dir/all-sdk.jsonl" || true
echo "== would fail in a run =="
jq -rs '[.[].antithesis_assert // empty] | group_by(.message)[]
  | select(if .[0].assert_type == "sometimes" then any(.hit and .condition) | not
           else any(.hit and (.condition | not)) or (.[0].must_hit and (any(.hit) | not)) end)
  | "\(.[0].display_type)\t\(.[0].message)"' "$dir/all-sdk.jsonl"
echo "== hits (true/false) =="
jq -rs '[.[].antithesis_assert // empty | select(.hit)] | group_by(.message)[]
  | "\(map(select(.condition)) | length)/\(map(select(.condition | not)) | length)\t\(.[0].display_type)\t\(.[0].message)"' "$dir/all-sdk.jsonl"
