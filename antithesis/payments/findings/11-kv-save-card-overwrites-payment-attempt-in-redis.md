# KV mode: payment-attempt updates write the caller's whole (possibly stale) copy to Redis; the async card save reliably reverts the authorization (refunds fail, 3DS payments never sync)

`once faults stop, a synced 3DS payment agrees with the processor`

When a payment saves its payment method (`setup_future_usage` with a customer), the response
handler spawns an async save (`save_pm_and_mandate` in
`crates/router/src/core/payments/operations/payment_response.rs`, v1). The spawned future
captures `payment_data.payment_attempt.clone()` **before** the connector response is applied to
the attempt (status still `Pending`/`AuthenticationPending`, no `connector_transaction_id`),
and once the card is saved calls

```rust
state.store.update_payment_attempt_with_attempt_id(
    payment_attempt,                                   // the pre-authorization copy
    PaymentAttemptUpdate::PaymentMethodDetailsUpdate { payment_method_id, .. }, ..)
```

For a Postgres-only merchant that is a column-level `UPDATE … SET payment_method_id = …`, which
is harmless. For a `RedisKv` merchant, `update_payment_attempt_with_attempt_id`
(`crates/storage_impl/src/payments/payment_attempt.rs`, RedisKv branch) writes
`update.apply_changeset(this)`: the **whole stale attempt** plus the new `payment_method_id`,
into the payment's Redis hash, replacing the attempt that `update_trackers` had just written with
the connector's response. (The drainer only replays the column-level update, so Postgres keeps
the correct row and Redis and Postgres now disagree.)

Since KV reads are Redis-first, the API then serves the pre-authorization attempt:

* a `succeeded` card payment has no `connector_transaction_id` and its attempt isn't `charged`, so
  refunds fail with `"Successful payment not found for the given payment id"`;
* a 3DS payment loses the connector transaction id, so every sync skips the connector call
  (`validate_psync_reference_id failed, hence skipping call to connector`): after the customer
  completes the challenge and the connector captures, Hyperswitch keeps reporting
  `processing` forever (`force_sync` included).

It lasts until the payment's Redis hash expires (`kv_config.ttl` after the **last** write; every
later KV write to the payment refreshes it while carrying the stale attempt forward).

## Reproduction

A KV-mode merchant (`POST /accounts/{id}/kv {"kv_enabled":true}`) with the dummy connector:

```bash
H=(-H "api-key: $KEY" -H 'Content-Type: application/json')
CARD='{"card":{"card_number":"4111111111111111","card_exp_month":"10","card_exp_year":"35","card_holder_name":"Ada","card_cvc":"123"}}'
PID=$(curl -s -X POST $R/payments "${H[@]}" -d "{\"amount\":1000,\"currency\":\"USD\",\"confirm\":true,
  \"customer_id\":\"cus_1\",\"email\":\"a@b.co\",\"setup_future_usage\":\"on_session\",
  \"customer_acceptance\":{\"acceptance_type\":\"offline\"},
  \"payment_method\":\"card\",\"payment_method_type\":\"credit\",\"payment_method_data\":$CARD}" | jq -r .payment_id)
sleep 2   # let the async card save finish
curl -s $R/payments/$PID "${H[@]}" | jq -c '{status, connector_transaction_id}'
curl -s -X POST $R/refunds "${H[@]}" -d "{\"payment_id\":\"$PID\",\"amount\":100}" | jq -c '{status, error: .error.message}'
```

Observed, KV merchant (9 of 10 succeeded payments; the 3DS variant with card `4000003800000446`
stayed `processing` after the challenge in 10 of 10):

```
{"status":"succeeded","connector_transaction_id":null}
{"status":null,"error":"Successful payment not found for the given payment id"}
```

Postgres for the same payment: `payment_attempt.status = charged`,
`connector_transaction_id = pp_00000078`. Same script on a Postgres-only merchant: 10 of 10
refunds succeed, 10 of 10 3DS payments sync to `succeeded`.

## Details

* Antithesis run: [`64587db1abdfb07af8386f42af7c69fa-68-0`](https://orbitinghail.antithesis.com/run?run_id=64587db1abdfb07af8386f42af7c69fa-68-0)
* Input hash: `-2997879230503825499`
* vtime: `55.54585492168553`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

In the run, 26 of the 34 failures of the property were KV-merchant 3DS payments left
`processing` while the processor had captured (or failed) them, with routers logging
`validate_psync_reference_id failed, hence skipping call to connector` on each sync: the same
symptom (the attempt in Redis lost its `connector_transaction_id`). The workload in that run did
**not** request card saving (no `setup_future_usage`; locally, without it no payment method is
saved and the attempt is not overwritten), so those payments lost the field through a different
writer. The common root is the KV update itself: `update_payment_attempt_with_attempt_id` in KV
mode writes the caller's entire copy of the attempt (`apply_changeset(this)`), so any update made
from a copy read before another update (a sync, the redirect callback, a confirm racing a
retrieve with `force_sync`) silently reverts that other update's fields. The save-card path above
is the deterministic instance; which concurrent writer did it in the Antithesis run isn't
identified from the logs.

Antithesis run [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0)
(processor excluded from faults; the workload sends `customer_id` but never `setup_future_usage`):
all 153 failures of the property are KV-merchant 3DS payments stuck in `processing`, each preceded
by `validate_psync_reference_id failed, hence skipping call to connector` on the sync. One happens
with no faults at all: input hash `5687856410729611195`, `pay_ant_000009`, created at vtime ~13.05
with baseline network (no fault events between 12.3 and 13.7); the redirect callback at 13.6509
already skipped the connector, 0.6 s after the create, and the payment still read `processing` at
40.73. Locally, the same request shapes did not lose the field: 10 non-3DS and 8 3DS KV payments
with a `customer_id` and no `setup_future_usage`, and 10 3DS payments whose redirect callback and
`force_sync` retrieve were sent concurrently, all kept `connector_transaction_id` and synced. The
writer in the runs is still unidentified.

Known status: no matching public report found.
