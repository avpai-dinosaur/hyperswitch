# Drainer panics when it can't get a Postgres connection, leaving the shard locked until its flag expires

`drainer never panics after startup`

`pg_connection` in `crates/drainer/src/connection.rs` acquires a pooled connection with
`.expect("Couldn't retrieve PostgreSQL connection")`. When Postgres is slow or unreachable for
longer than the pool's connection timeout (a pause, restart, network blip or failover), the
`drainer_handler` task panics instead of returning an error:

```
thread 'tokio-rt-worker' panicked at crates/drainer/src/connection.rs:61:6:
Couldn't retrieve PostgreSQL connection: TimedOut
```

The panic unwinds out of `drainer_handler` (`crates/drainer/src/handler.rs`) before it runs
`store.make_stream_available(...)` and `active_tasks.fetch_sub(1)`:

* the shard's `<stream>_in_use` flag stays set, so no drainer drains that shard until the flag
  expires (`redis.default_ttl`, 300 s by default). KV writes in that shard reach Postgres
  minutes late, after the outage is over; the same applies to any later outage, and with the
  KV TTL (`kv_config.ttl`) at its 900 s default, a few overlapping stalls bring reads close to
  falling back to stale Postgres rows;
* `active_tasks` is never decremented, so `shutdown_listener`, which waits for
  `active_tasks == 0`, can no longer complete a graceful shutdown in that process (from code).

The non-panicking error path the handler already has (`drainer_result` logged, stream
unlocked) is what this case needs: map the pool error into `DrainerError` and return it.

## Reproduction

Drainer running with Redis and Postgres; a KV-mode merchant (`POST /accounts/{id}/kv`).

```bash
# Hold every shard so the next KV write stays queued.
for i in $(seq 0 63); do redis-cli SET "{shard_$i}_DRAINER_STREAM_in_use" true EX 600; done
curl -s -X POST $R/payments -H "api-key: $KEY" -H 'Content-Type: application/json' \
  -d '{"amount":1000,"currency":"USD","confirm":false}' >/dev/null      # queues drainer entries
docker pause postgres                                                     # Postgres unreachable
for i in $(seq 0 63); do redis-cli DEL "{shard_$i}_DRAINER_STREAM_in_use"; done
sleep 20; docker logs drainer 2>&1 | grep -A1 panicked
redis-cli --scan --pattern '*_in_use'                                     # flags left behind
docker unpause postgres; sleep 10
for i in $(seq 0 63); do redis-cli XLEN "{shard_$i}_DRAINER_STREAM"; done | paste -sd+ | bc   # still queued
```

Observed:

```
thread 'tokio-rt-worker' (21) panicked at crates/drainer/src/connection.rs:61:6:
Couldn't retrieve PostgreSQL connection: TimedOut
thread 'tokio-rt-worker' (8) panicked at crates/drainer/src/connection.rs:61:6:
{shard_14}_DRAINER_STREAM_in_use  ttl=37
{shard_31}_DRAINER_STREAM_in_use  ttl=36
10s after Postgres is back: 5 entries still queued (until the flags expire)
```

## Details

* Found by the Antithesis workload's local fault-injection run (`scripts/local-chaos.sh`, seed 1:
  23 drainer panics during Postgres stops/pauses/partitions; the `drainer never panics after
  startup` panic-hook assertion fired); confirmed by the reproduction above.
* Antithesis run [`64587db1abdfb07af8386f42af7c69fa-68-0`](https://orbitinghail.antithesis.com/run?run_id=64587db1abdfb07af8386f42af7c69fa-68-0)
  (network faults only): 775 drainer panics at `connection.rs:61`. Observed consequence, input hash
  `2955271277738683309`, vtime `205.4375`: `pay_ant_000210` (KV merchant) was created and
  acknowledged at vtime ~22.8; its drainer shard was backlogged (stalled shards plus partitions; a
  drainer logged entries ~97 s old still unprocessed at vtime 117.75); 182.6 s after the last write
  its Redis hash expired (`kv_config.ttl` 180 s in this workload, 900 s upstream), the read fell
  back to Postgres (`kv read missed redis and fell back to postgres`), and `GET /payments/{id}`
  returned `404 HE_02` for an acknowledged payment. The KV TTL runs from the last write whether or
  not the drainer has copied the data, so any drainer backlog longer than the TTL makes
  acknowledged objects disappear from reads (and lets a duplicate create with the same id
  succeed) until the drainer catches up.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: no matching public report found.
