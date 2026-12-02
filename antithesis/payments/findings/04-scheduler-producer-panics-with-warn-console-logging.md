# Scheduler producer panics ("Span not found, this is a bug") with `log.console.level = "WARN"` and the default log format; no process-tracker task ever runs

`scheduler never panics after startup` / `the scheduler resolves pending refunds once faults stop`

With `[log.console] log_format = "default"` and `level = "WARN"` (or any
`filtering_directive` that filters out Hyperswitch's INFO spans, e.g. `"warn"`, both
documented in `config/config.example.toml`), the scheduler **producer** panics on its first
fetch:

```
thread 'main' panicked at .../tracing-subscriber-0.3.19/src/fmt/fmt_layer.rs:833:33:
Span not found, this is a bug
   ...
   6: <tracing::span::Span>::new
   7: <storage_impl::kv_router_store::KVRouterStore<ReplicaStore> as scheduler::db::process_tracker::ProcessTrackerInterface>::find_processes_by_time_status
   9: scheduler::producer::fetch_producer_tasks::{closure#0}::{closure#0}
  10: scheduler::producer::run_producer_flow::<router::routes::app::SessionState>::{closure#0}::{closure#0}
  11: scheduler::producer::start_producer::<...>
```

`router_env::setup` (`crates/router_env/src/logger/setup.rs`) adds the console
`fmt::layer().pretty()` with a per-layer `EnvFilter` (`.with_filter(console_filter)`) next to
unfiltered layers (`StorageSubscription`, the Deja layers). When the per-layer filter disables
the INFO spans that the unfiltered layers still enable, creating the span in
`find_processes_by_time_status` panics inside `tracing-subscriber`'s fmt layer.

The panic happens inside `lock_acquire_release` (`crates/scheduler/src/utils.rs`), after
`PRODUCER_LOCKING_KEY` is taken and before it is released, on the main thread, so the process
exits holding the lock. A restarted producer (as under Kubernetes) then logs
`Lock not acquired, previous fetch still in progress` every loop until the lock's TTL
(`producer.lock_ttl`, 160 s) expires, takes the lock, panics again, and so on. The producer
never completes a fetch, so **no process-tracker task is ever handed to the consumer**:
payment syncs, refund syncs and token-deletion tasks all stay in status `new`, and payments
and refunds waiting on a connector are never synced in the background.

`log_format = "json"` (the deployments' format, which uses `router_env`'s
`FormattingLayer`) at `WARN` does not panic, and `level = "INFO"` with the default format
does not either.

## Reproduction

Run the scheduler producer and consumer against Postgres, Redis and Superposition with the
default console format at WARN, create a few payments or refunds that schedule sync tasks
(any `processing` payment or `pending` refund), and look at `process_tracker`:

```bash
# scheduler config: [log.console] enabled = true, level = "WARN", log_format = "default"
SCHEDULER_FLOW=producer ./scheduler -f config/docker_compose.toml   # panics within one loop interval
SCHEDULER_FLOW=consumer ./scheduler -f config/docker_compose.toml

psql -c "select name, status, count(*) from process_tracker group by 1, 2;"
```

Observed after ~3 minutes of workload, WARN + default format:

```
DELETE_TOKENIZE_DATA_WORKFLOW|new|245
PAYMENTS_SYNC|new|743
SYNC_REFUND|new|344
```

Same workload, INFO + default format, or WARN + json format:

```
PAYMENTS_SYNC|pending|56
PAYMENTS_SYNC|finish|381
SYNC_REFUND|finish|272
...
```

## Details

* Found by the Antithesis workload's local runs (`antithesis/payments`): the
  `scheduler never panics after startup` assertion (a panic hook in the scheduler binary)
  fired, and the eventually check that pending refunds resolve failed. Confirmed by the
  WARN/INFO/json comparison above.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105, tracing-subscriber 0.3.19
* Known status: no matching public report found.
