# Scheduler: process-tracker tasks are stranded in `processing` forever when a consumer dies mid-batch (or a stream append fails)

`the scheduler resolves pending refunds once faults stop`

Once the producer hands a task to the consumer, nothing ever retries it if the consumer
doesn't finish it, so a payment sync or refund sync can be lost for good:

* **Producer** (`crates/scheduler/src/utils.rs`, `update_status_and_append`): sets each task
  in the batch to `Processing`, then `XADD`s the batch to `SCHEDULER_STREAM`. The producer only
  ever fetches tasks in `New` or `Pending` (`fetch_producer_tasks`).
* **Consumer** (`get_batches` / `fetch_consumer_tasks`): `XREADGROUP`s a batch, then immediately
  `XACK`s **and `XDEL`s** it, then sets the tasks to `ProcessStarted` and runs them. Each
  consumer process has a fresh random name (`consumer_<uuid>`), and nothing claims or replays
  entries.
* **Recovery:** the `Cleaner` flow, which would call `reinitialize_limbo_processes`, is a stub
  (`crates/scheduler/src/scheduler.rs`: `"This flow has not been implemented yet!"`).

So a consumer that is killed, OOMs, or loses its Redis/Postgres connection between reading a
batch and finishing it leaves every task of the batch in `Processing` or `ProcessStarted`
forever. A rolling deploy of the consumer can do the same.

A second path: when the producer's `XADD` fails (e.g. Redis unreachable), its compensation in
`update_status_and_append` sets the tasks' status to `Processing` **again**, rather than back
to `New`/`Pending`, so those tasks are stranded without ever reaching the stream.

A third path (from code, seen in Antithesis run `64587db1abdfb07af8386f42af7c69fa-68-0`, not
reproduced separately): when a `SYNC_REFUND` task's execution fails,
`RefundWorkflowRouter::error_handler` (`crates/router/src/workflows/refund_router.rs`) only logs
"Failed while executing workflow" and returns `Ok(())`. The task stays in `ProcessStarted` and is
neither retried nor finished. In the run this happened both for transient errors (2057 such
events, mostly Postgres pool `Timed out in bb8`) and for a refund whose connector call had timed
out (`connector_refund_id: null`; the sync failed with "Missing connector transaction ID"): e.g.
`ref_ant_000003` stayed `pending` through vtime 400 with no scheduler deaths in the timeline.

A fourth path (from code; seen in Antithesis run `8b5786f45a5167bfb560f65363eda25b-68-0`, input
hash `-8820481402984306280`, medium confidence for that instance): the consumer creates its group
on every loop with `consumer_group_create(.., RedisEntryId::AfterLastID)` (`XGROUP CREATE … $`,
`crates/scheduler/src/consumer.rs`) and ignores the error. Entries the producer added to
`SCHEDULER_STREAM` before the group first exists are never delivered to any consumer, and their
tasks are already `Processing`. This happens whenever the producer runs before any consumer has
created the group: a first deployment with consumers not yet up, or after Redis loses the stream
and group. In the run the consumer was killed about 1 s after starting and then crash-looped on
startup until vtime 40.3, while the producer handed over batches at 33.72 and 38.72; the 8
refunds in those batches (the earliest ones) never resolved, and the 11 later ones did.

Relatedly, a producer that exits because Redis is unreachable can't release `PRODUCER_LOCKING_KEY`
(`release_pt_lock` fails), so its replacement logs "Lock not acquired" until `producer.lock_ttl`
(160 s) expires: no tasks are scheduled for that long after every such exit. The lock can also
outlive `lock_ttl` without any exit: `acquire_pt_lock` (`crates/scheduler/src/db/queue.rs`) sets
it with `SET NX` and no expiry argument, which applies `redis.default_ttl` (300 s), then calls
`EXPIRE` to `lock_ttl` separately; if Redis fails between the two (the `EXPIRE` and the cleanup
`DEL` both fail), the lock keeps 300 s and the still-running producer locks itself out (seen in
run `8b5786f4…`, input hash `6153090605893690129`: "Failed to set expiry for key value in Redis"
at vtime 61.07, then "Lock not acquired" 51 times from 66.0 to the end of the timeline at 315.9).

The effect for users: a refund the connector settles stays `pending` in Hyperswitch, and a
`processing` payment is never synced, until someone calls the API with `force_sync=true`.

Under fault injection (consumer kills/stops/partitions and Redis partitions over 15 minutes),
224 tasks ended up stuck (`SYNC_REFUND|processing|144`, `PAYMENTS_SYNC|processing|86`), and 24
of 239 pending refunds were still `pending` four minutes after all faults stopped, although the
processor had settled every one of them.

## Reproduction

Deterministic version of "consumer reads a batch and dies before finishing it": with the
consumer stopped, create a refund the connector answers with `processing` (the dummy-connector
mock settles it 4 s later), let the producer queue its sync task, perform the consumer's
read/ack/delete with `redis-cli`, then start a real consumer.

```bash
# Postgres, Redis, router, producer and processor running; consumer NOT running.
# Create a pending refund (any connector that answers refunds with "processing").
RID=$(curl -s -X POST $R/refunds -H "api-key: $KEY" -H 'Content-Type: application/json' \
      -d "{\"payment_id\":\"$PID\",\"amount\":500}" | jq -r .refund_id)
sleep 45   # the producer moves the SYNC_REFUND task to `processing` and XADDs it

redis-cli XGROUP CREATE SCHEDULER_STREAM SCHEDULER_GROUP 0
ID=$(redis-cli XREADGROUP GROUP SCHEDULER_GROUP consumer_crashed COUNT 1 STREAMS SCHEDULER_STREAM '>' | sed -n 2p)
redis-cli XACK SCHEDULER_STREAM SCHEDULER_GROUP "$ID"; redis-cli XDEL SCHEDULER_STREAM "$ID"
# (exactly what a consumer does before it starts the work; then it "crashes")

SCHEDULER_FLOW=consumer ./scheduler -f config/docker_compose.toml &   # a fresh consumer
sleep 150
psql -c "select id, status, retry_count, updated_at from process_tracker where name='SYNC_REFUND';"
curl -s $R/refunds/$RID -H "api-key: $KEY" | jq -c '{refund_id, status}'
```

Observed (task untouched since the producer queued it, refund still pending, connector settled):

```
REFUND_WORKFLOW_ROUTER_SYNC_REFUND_refid_EWgXQk9uH7mtaGGYO7mG|processing|0|2026-12-02 04:11:33.795785
{"refund_id":"ref_jnrVcRcpEB0QxRyfbRir","status":"pending"}
```

## Details

* Found by the Antithesis workload's local fault-injection run (`antithesis/payments/scripts/local-chaos.sh`,
  seed 1), confirmed by the reproduction above. Antithesis launches were blocked at the time.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: no matching public report found. The background survey had flagged the
  ack-before-run design from code reading; related past fixes (#14330, #14359) addressed task
  creation, not recovery.
