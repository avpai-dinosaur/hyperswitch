#!/bin/sh
# Runs a Hyperswitch process and restarts it when it exits on its own, as a
# Kubernetes Deployment would: router, scheduler and drainer shut themselves
# down when they lose Redis and rely on the orchestrator to restart them.
# Antithesis kills and stops take the whole container (and this loop) down,
# so this never cancels a fault. SIGTERM/SIGINT are passed on to the process.
child=0
stopping=0
trap 'stopping=1; [ "$child" -ne 0 ] && kill -TERM "$child" 2>/dev/null' TERM INT
while :; do
  "$@" &
  child=$!
  wait "$child"; status=$?
  while kill -0 "$child" 2>/dev/null; do wait "$child"; status=$?; done
  [ "$stopping" -eq 1 ] && exit 0
  echo "supervise: '$*' exited with status $status; restarting in 2s" >&2
  sleep 2
done
