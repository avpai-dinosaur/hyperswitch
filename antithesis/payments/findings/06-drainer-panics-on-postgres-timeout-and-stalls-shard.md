# Drainer panics when it can't get a Postgres connection; the panic leaves the shard locked and stops the drainer from ever restarting after a Redis outage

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
  `active_tasks == 0`, never completes. That is the drainer's recovery path from a Redis outage:
  when Redis has been unreachable for `max_failure_threshold_seconds`, `RedisConnectionPool::on_error`
  sends the shutdown signal, stops monitoring, and the drainer is expected to exit and be
  restarted with fresh connections. After even one panic, the drainer logs
  `The redis server failed` and then keeps running forever, with whatever Redis connection it
  has, and its supervisor never restarts it.

If that connection doesn't come back, the drainer drains nothing for the rest of its life. The
redis-rs `ConnectionManager` (1.2.0) reconnects only on errors it classifies as a dropped
connection; a response timeout (`io::ErrorKind::TimedOut`, after `default_command_timeout`) is
"retry immediately", so a connection that stops answering is never replaced. Once a KV object's
Redis hash expires (`kv_config.ttl` after its last write) without the drainer having copied it,
reads fall back to Postgres: acknowledged payments return 404, acknowledged updates are reverted,
and `GET /payments/list` (Postgres) disagrees with `GET /payments/{id}` (Redis).

The non-panicking error path the handler already has (`drainer_result` logged, stream
unlocked) is what this case needs: map the pool error into `DrainerError` and return it.
Decrementing `active_tasks` in a drop guard would also keep a future panic from blocking
shutdown.

## Reproduction

Drainer (under a supervisor that restarts it when it exits) running with Redis and Postgres; a
KV-mode merchant (`POST /accounts/{id}/kv`).

```bash
# 1. Panic the drainer. Hold every shard so the next KV write stays queued.
for i in $(seq 0 63); do redis-cli SET "{shard_$i}_DRAINER_STREAM_in_use" true EX 600; done
curl -s -X POST $R/payments -H "api-key: $KEY" -H 'Content-Type: application/json' \
  -d '{"amount":1000,"currency":"USD","confirm":false}' >/dev/null      # queues drainer entries
docker pause postgres                                                     # Postgres unreachable
for i in $(seq 0 63); do redis-cli DEL "{shard_$i}_DRAINER_STREAM_in_use"; done
sleep 20; docker logs drainer 2>&1 | grep -A1 panicked
redis-cli --scan --pattern '*_in_use'                                     # flags left behind
docker unpause postgres; sleep 10
for i in $(seq 0 63); do redis-cli XLEN "{shard_$i}_DRAINER_STREAM"; done | paste -sd+ | bc   # still queued

# 2. Make Redis unreachable for longer than max_failure_threshold_seconds (5 s).
sleep 70                                   # let the leftover flags expire (redis.default_ttl 60 here)
docker stop -t 1 redis; sleep 10; docker start redis; sleep 30
docker logs drainer 2>&1 | grep -E 'shutting down|The redis server failed|Terminating drainer'
docker top drainer                         # the drainer process is still the original one
```

Observed:

```
thread 'tokio-rt-worker' (21) panicked at crates/drainer/src/connection.rs:61:6:
Couldn't retrieve PostgreSQL connection: TimedOut
thread 'tokio-rt-worker' (8) panicked at crates/drainer/src/connection.rs:61:6:
{shard_14}_DRAINER_STREAM_in_use  ttl=37
{shard_31}_DRAINER_STREAM_in_use  ttl=36
10s after Postgres is back: 5 entries still queued (until the flags expire)

Redis has been unreachable for 8s (threshold: 5s), shutting down
The redis server failed
(no "Terminating drainer"; the same drainer process was still running 4m48s later, 0 restarts)
```

Without step 1 (no earlier panic), the same Redis stop makes the drainer exit with status 0 and
its supervisor restarts it. Locally the hung drainer's Redis connection recovered (it saw the
reset and reconnected), so it kept draining; the Antithesis run below shows the case where it
doesn't.

## Details

* Antithesis run: [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0)
* Input hash: `4853545210210751959` (also `7159360193404502681`, `162393427316698261`,
  `-7205976547852318939`, `6729134192734137683`; list/retrieve disagreement on
  `-5065251766065647005`)
* vtime: `574.3455`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

What happened in that run: drainer2 panicked at `connection.rs:61` four times (vtime 283–288),
drainer1 twelve times (302–317). drainer2 crossed the Redis failure threshold at 304.4 and drainer1
at 321.6 (Redis was killed at 312.5 and back at 315.6; AOF with `appendfsync always`, no data
lost). Neither exited: both kept pid 22 to the end of the branch, while routers and the scheduler
consumer that crossed the same threshold exited, were restarted and recovered (across the run,
715 other drainer exits after a Redis failure restarted normally). From 339 to 672, after all
faults had stopped at 328.9, every Redis command of both drainers timed out after 30 s
(`lock_stream … Failed to set key value in Redis … timed out`,
`Failed to read entries from Redis stream … timed out`), so no shard was drained. Then, for a
KV merchant:

* `pay_ant_001043`, acknowledged, last written before 328.9: `GET /payments/{id}?force_sync=true`
  at 574.34 returned `404 HE_02 Payment does not exist` (router logged
  `kv read missed redis and fell back to postgres`): its insert never reached Postgres
  (`acknowledged payments survive once faults stop`);
* `pay_ant_001041`, acknowledged as `cancelled`, read back as `requires_payment_method` at 574.35
  (`a payment never leaves a terminal status`);
* `pay_ant_001007`: the list showed `processing` (Postgres), retrieve showed
  `requires_customer_action` (Redis), still at 696.69 after 120 s of retries
  (`once faults stop, the payments list agrees with payment retrieve`).

What kept the drainers' Redis connection from answering after Redis came back isn't identified
from the logs (drainer2's subscriber connection did get a `Disconnection` push at 312.49).

The same happened in run [`763b16010e2aadeea21a1444983bee17-68-0`](https://orbitinghail.antithesis.com/run?run_id=763b16010e2aadeea21a1444983bee17-68-0):
both drainers panicked at `connection.rs:61` around vtime 250, crossed the Redis threshold, and
logged `lock_stream` Redis timeouts for the rest of the run; acknowledged KV payment
`pay_ant_001068` returned 404 at vtime 573.15 (input hash `6155376143575738309`) and
`pay_ant_001063` was listed `processing` but retrieved `succeeded` at 695.10.

Earlier evidence:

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
* Known status: no matching public report found.
