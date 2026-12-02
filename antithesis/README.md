# Antithesis workloads for Hyperswitch

## `payments/`: payments, refunds and KV storage under faults

**What it tests.** The v1 REST API of two router replicas sharing Postgres and Redis,
with two drainers, the scheduler (producer + consumer), and a mock card processor
reached over the network. Two merchants: `antkv_merchant` in Redis KV storage mode
(writes go to Redis and the drainer copies them to Postgres) and `antpg_merchant`
Postgres-only, both routed to the `phonypay` dummy connector.

**Deployment** (`payments/config/docker-compose.yaml`): `postgres` (schema migrated at
image build), `redis` (AOF, fsync always), `router1`, `router2`, `drainer1`, `drainer2`,
`scheduler-producer`, `scheduler-consumer`, `processor`, `driver`. Hyperswitch processes
run under `supervise`, which restarts a process that exits on its own (they exit when
they lose Redis and rely on their orchestrator, like a Kubernetes Deployment); Antithesis
kills still take the whole container down. Faults hit everything but `driver` and
`processor` (`--fault-tolerance high_availability --fault-exclusions '^(driver|processor)$'`).

**Mock processor** (`payments/driver/src/bin/processor.rs`): speaks the dummy connector's
HTTP protocol, so router↔processor calls cross a faultable network. It attributes each
charge to a Hyperswitch payment (via the `return_url` the router sends) and records double
charges and over-refunds. It never rejects an over-refund, so refund limits are enforced by
Hyperswitch alone. Card numbers pick the behaviour: succeed, decline, 3DS redirect, pending
refunds, failing refunds, processor 500.

**Driver** (`payments/driver/src/main.rs`, Rust + hegel): waits for the routers and processor,
creates an organization, both merchants, API keys and connectors, enables KV for one merchant,
runs a warm-up payment on each router for each merchant, reports setup complete, waits for
`/workload-active`, then runs a concurrent state machine: create payments (with and without
confirm, duplicate ids, the same id under the other merchant), confirm, retrieve (with and
without `force_sync`), finish 3DS at the processor and return via the redirect endpoint,
update the amount of unconfirmed payments, cancel, create refunds (full, partial, too large, duplicate ids; including on old payments,
after KV entries could have expired), retrieve refunds, list payments, audit the processor, rotate and revoke API keys.
Rare `eventually`: stops faults, waits for routers, then checks recovery and convergence,
and ends the timeline.

**Properties** (assertion messages): a payment/refund never reports two different terminal
statuses or leaves a terminal status; only one create succeeds per merchant and payment id;
acknowledged payments and refunds are never lost; succeeded refunds never exceed the payment
amount; responses have the created/requested amounts; a succeeded payment has received its
full amount; a terminal payment is never confirmed again; a synced 3DS payment never shows
the opposite of the processor's outcome; payment lists only show the merchant's own payments,
never repeat one, respect `limit`; the processor charges each payment at most once and never
refunds more than it charged; once faults stop: routers recover, the scheduler resolves
pending refunds, synced 3DS payments agree with the processor, acknowledged payments survive,
the payments list (Postgres) agrees with retrieve (Redis-first), a succeeded payment was
charged exactly its amount at the processor, every router rejects revoked API keys (also
checked during the run, 10 s after revocation). In Hyperswitch's own code
(`payments/sut/antithesis.patch`): router/scheduler/drainer never panic, the drainer parses
every stream entry, drainer updates match a row, plus reachability markers on KV and drainer
failure paths.

**Config differences from upstream** (`payments/scripts/gen-sut-config.py`):
`kv_config.ttl` 180s (upstream 900s) so Redis entries expire within a timeline, and the
drainer's `redis.default_ttl` 60s (upstream 300s; it bounds the drainer's stream-lock flag),
keeping upstream's ratio.

**Build, run, launch** (from `antithesis/payments`):

```sh
scripts/build.sh                        # all images (SUT build is long the first time)
scripts/local-run.sh 300                # local loop, no faults; prints failing assertions
EVENTUALLY_AFTER_SECS=120 scripts/local-run.sh 400   # local loop with the eventually
scripts/launch.sh 12 "short run"        # check the compute budget first
```

Instrumentation: Hyperswitch's crates and the driver crate are built with Antithesis
coverage instrumentation (`sut/rustc-wrapper.sh` adds the flags to those crates only),
`release-fast` profile (no LTO).

**Local fault injection** (when Antithesis runs aren't available): `scripts/local-chaos.sh
<secs> <seed>` kills, stops, pauses and disconnects SUT containers while the driver runs, then
lets the eventually check recovery. `KEEP=1 DRIVER_TRACE=1 scripts/local-run.sh` keeps the stack
up and logs every request for investigating a failure.

**Findings** are in `payments/findings/` (summary table in `STATUS.md`).
