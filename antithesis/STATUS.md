# Status / blockers

## BLOCKER (2026-12-02 03:48 UTC): every Antithesis launch is rejected

`snouty launch` returns `Error: the Antithesis API rejected the request — Note: Request
validation failed.` (HTTP 400 from the tenant, trace id e.g. `f56e98f050a7fb75230b86bc0efa7907`)
for every request, including a trivial one-container config, with any parameters.
`snouty doctor` passes. The last run anyone launched on the tenant was at 02:46 UTC
(`8ba0943d…`, influxdb3-core). No compute hours have been spent on this task.

What I ruled out: compose anchors, a public `redis` image, test templates in two containers,
image sizes (now ~5 GB total), report recipients, tier/setup-timeout, VCS params. A trivial
config fails the same way, so the cause is on the tenant/API side (for example a compute cap
or permission), not the workload.

**Needs you:** check the tenant's compute cap / launch permissions, or contact
<support@antithesis.com> with the trace id above. `~/hs-retry-launch.sh` retries the full
build/validate/launch every 20 minutes; meanwhile I test locally with a fault injector
(`payments/scripts/local-chaos.sh`).

## Findings so far (`payments/findings/`)

| # | Finding | How found | Confidence |
|---|---------|-----------|------------|
| 01 | KV mode: refunds can exceed the captured amount after the payment's Redis entry expires | workload (local + fault injection), reproducer | confirmed |
| 02 | KV mode: duplicate `refund_id` returns 500 instead of 400 | workload smoke run, reproducer | confirmed |
| 03 | Router can't start while Superposition is down despite `backup_file_path` | bring-up, reproducer | confirmed |
| 04 | Scheduler producer panics with WARN + default log format; no task ever runs | workload (panic hook + eventually), reproducer | confirmed |
| 05 | Scheduler tasks stranded in `processing` when a consumer dies mid-batch / append fails | fault injection, reproducer | confirmed |
| 06 | Drainer panics on Postgres connection timeout and leaves its shard locked | fault injection (panic hook), reproducer | confirmed |
| 07 | Revoked API key keeps authenticating for up to ~1 h (stale cache write-back; open PR #14981) | fault injection, reproducer | confirmed, known fix pending |
| 08 | Rejected amount update on a 3DS-pending payment still changes its amount; payment succeeds for an amount never charged | workload (processor ledger), reproducer | confirmed |
| 11 | KV: payment-attempt updates write a stale whole copy to Redis; the async card save reverts the authorization (refunds fail, 3DS never syncs) | Antithesis run 64587db1 symptom + deterministic reproducer | confirmed |
| 10 | A transient Redis/Postgres error during API-key auth returns 401 "invalid API key" | Antithesis run 64587db1 + reproducer | confirmed |
| 09 | After a short Redis restart, routers never resubscribe to cache invalidations; revoked keys/config changes stay stale on every router | fault injection, reproducer | confirmed |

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
  `A Tokio 1.x context was found, but it is being shutdown.` (`tokio-1.50.0/src/runtime/time/entry.rs:602`)
  1.4 s after a fault stopped Redis and 11 ms before router2 logged "The redis server failed" and
  began stopping its server; so it isn't router2's main runtime shutting down, probably a timer on
  a runtime some component creates and drops. No backtrace (RUST_BACKTRACE is off in runs); a
  debugging session at that moment could get one.
