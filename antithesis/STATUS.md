# Status / blockers

## Launches

Launching works again (since 2026-12-02 ~14:30 UTC) through a workaround in
`payments/scripts/launch.sh`. The tenant now type-checks launch params, but snouty 0.11.0 sends
every param as a JSON string, so:

* `antithesis.is_ephemeral` (sent when there's no `--source`) is rejected: `launch.sh` passes
  `--source hyperswitch`;
* `antithesis.max_compute_hours` is rejected: when snouty's request fails, `launch.sh` resends
  snouty's printed params with `max_compute_hours` as a number straight to
  `/api/v1/launch/basic_test`.

(Before that, from 03:20 UTC, every launch was rejected with "Request validation failed"; the
cause was this type check.) Runs and hours: `payments/findings/RUNS.md`.

## Findings so far (`payments/findings/`)

| # | Finding | How found | Confidence |
|---|---------|-----------|------------|
| 01 | KV mode: refunds can exceed the captured amount after the payment's Redis entry expires | workload (local + fault injection), reproducer | confirmed |
| 02 | KV mode: duplicate `refund_id` returns 500 instead of 400 | workload smoke run, reproducer | confirmed |
| 03 | Router can't start while Superposition is down despite `backup_file_path` | bring-up, reproducer | confirmed |
| 04 | Scheduler producer panics with WARN + default log format; no task ever runs | workload (panic hook + eventually), reproducer | confirmed |
| 05 | Scheduler tasks stranded in `processing` when a consumer dies mid-batch / append fails / sync errors are swallowed / batches predate the consumer group; producer lock can outlive lock_ttl | fault injection, reproducer, Antithesis runs 1-2 | confirmed (group/lock variants from code + run evidence) |
| 06 | Drainer panics on Postgres connection timeout: shard stays locked, and the drainer can no longer exit/restart after a Redis outage (run 2: drained nothing for 330+ s, acked KV payments lost/reverted) | fault injection (panic hook), reproducer, Antithesis runs 1-2 | confirmed |
| 07 | Revoked API key keeps authenticating for up to ~1 h (stale cache write-back; open PR #14981) | fault injection, reproducer | confirmed, known fix pending |
| 08 | Rejected amount update on a 3DS-pending payment still changes its amount; payment succeeds for an amount never charged | workload (processor ledger), reproducer | confirmed |
| 11 | KV: payment-attempt updates write a stale whole copy to Redis; the async card save reverts the authorization (refunds fail, 3DS never syncs) | Antithesis run 64587db1 symptom + deterministic reproducer | confirmed |
| 10 | A transient Redis/Postgres error during API-key auth returns 401 "invalid API key" | Antithesis run 64587db1 + reproducer | confirmed |
| 09 | After a short Redis restart, routers never resubscribe to cache invalidations; revoked keys/config changes stay stale on every router | fault injection, reproducer | confirmed |
| 12 | Payment retrieve returns 404 "Payment does not exist" when listing the payment's refunds/disputes/captures/authorizations hits a transient storage error | Antithesis run 763b1601 (acked KV payment 404 during a Redis stop) + deterministic reproducer | confirmed |
| 13 | KV: when the drainer-stream append fails after the Redis hash write, the write is served as committed and silently reverts when the Redis entry expires | Antithesis run 8b5786f4 (subagent triage) + deterministic reproducer (Redis ACL denies XADD) | confirmed |

## Open anomalies (not yet root-caused)

* `payment retrieve succeeds once faults stop` (local chaos, seed 5): after faults stopped,
  `GET /payments/pay_ant_013745?force_sync=true` on a KV merchant returned
  `400 IR_39 No eligible connector was found for the current payment method configuration`.
  The payment was created without a payment method, then a confirm on router2 timed out (router2
  faulted) and later cancels/updates timed out too (API lock likely held by the interrupted
  confirm). Killing a router at varying points of a confirm locally left payments in
  `requires_payment_method`, `processing` or `requires_customer_action`, all of which sync fine,
  so the state that yields IR_39 is not reproduced yet.
* `router never panics after startup` (Antithesis run `8b5786f45a5167bfb560f65363eda25b-68-0`,
  input hash `-5501261199429569196`, vtime `427.8886`): router2 panicked on a `tokio-rt-worker` with
  `A Tokio 1.x context was found, but it is being shutdown.` (`tokio-1.50.0/src/runtime/time/entry.rs:602`,
  the assert in `TimerEntry::poll_elapsed` that the timer's runtime is still running), 1.4 s after
  a fault stopped Redis. 11 ms later router2 logged `Channel receiver error: channel closed`
  (`crates/router/src/lib.rs:511`, `receiver_for_error`): the oneshot sender held by the cache
  store's `RedisConnectionPool::on_error` monitor was dropped without sending, so the panicking
  task was that monitor (its `sleep` / `timeout(ping)`). Effect: router2 kept serving with no Redis
  monitor, so a later long Redis outage would no longer make it exit and restart. Which runtime
  had shut down is not established: Hyperswitch creates none besides `#[tokio::main]`; a candidate
  is a redis-rs shared reconnect future whose backoff `Sleep` was created while it was polled on an
  actix-web worker's runtime. No backtrace (runtime binaries are stripped and RUST_BACKTRACE is
  off); a debugging session at that moment could get one.
* Benign, not a finding: `scheduler never panics after startup` (run `763b16010e2aadeea21a1444983bee17-68-0`,
  e.g. input hash `-8110566581559091934`, vtime 352.92): the producer panics *after* logging
  "Scheduler shut down", while its runtime shuts down: async-bb8-diesel 0.3.0
  `ConnectionManager::run_blocking` unwraps the `spawn_blocking` join, which is
  `JoinError::Cancelled` during runtime shutdown (`connection_manager.rs:57`).
