# A confirm whose payment_intent write commits but whose payment_attempt write fails leaves the payment stuck in `processing`: force_sync returns 400 IR_39, and confirm/cancel/update are refused

`payment retrieve succeeds once faults stop`

`PaymentConfirm::update_trackers` (`crates/router/src/core/payments/operations/payment_confirm.rs`,
v1) moves the payment to `processing` before calling the connector. It writes the two rows as
two independent spawned tasks, each on its own pooled connection, and joins them:

```rust
let payment_attempt_fut = tokio::spawn(async move {            // :3049  ConfirmUpdate: status, connector,
    m_db.update_payment_attempt_with_attempt_id(..).await       //        merchant_connector_id, payment_method, ...
});
let payment_intent_fut = tokio::spawn(async move {             // :3196  status = processing
    m_db.update_payment_intent(..).await
});
let (payment_intent, payment_attempt) = tokio::try_join!(      // :3295
    utils::flatten_join_error(payment_intent_fut),
    utils::flatten_join_error(payment_attempt_fut),
)?;
```

There is no transaction and nothing undoes one write when the other fails
(`restore_pre_call_state` only runs for connector-side rejections). When the attempt write fails
(a pool timeout, a cancelled or failed statement, a dropped connection) and the intent write
commits, the confirm returns 500 before the connector is called, and the payment is left with:

* `payment_intent.status = processing`
* the attempt unchanged from before the confirm: for a payment created without a payment
  method, `payment_method_awaited` with no `connector`, `merchant_connector_id` or
  `payment_method`.

That state can't be left:

* `GET /payments/{id}?force_sync=true` sees an in-progress intent, finds no connector on the
  attempt (`try_get_attempt_connector` → None, `payments/routing.rs`) and routes from scratch;
  with no payment method nothing is eligible, and `plan_payment_execution_after_routing` fails
  with `IncorrectPaymentMethodConfiguration` → `400 IR_39 "No eligible connector was found for
  the current payment method configuration"` (`payments.rs`, `connectors.first().ok_or(..)`);
* confirm, cancel and update all return `400 IR_16 "... because it has status processing"`;
* without `force_sync`, the payment reads `processing` forever, although no processor was ever
  called.

(If the payment was created with a card, the same half-applied confirm is undone by the next
`force_sync`, which routes to the connector, skips the psync, and resets the status to
`requires_confirmation`.)

Fix direction: write the intent and attempt in one transaction (Postgres mode) or write the
attempt before the intent; undo the writes when `update_trackers` fails before the connector
call; and on sync, when the attempt records no connector, return the stored state instead of
routing.

## Reproduction

Postgres-only merchant with a connector. Make exactly the attempt write fail, by holding a row
lock on the attempt and cancelling the blocked `UPDATE`:

```bash
H=(-H "api-key: $KEY" -H 'Content-Type: application/json')
curl -s -X POST $R/payments "${H[@]}" -d "{\"payment_id\":\"$PAY\",\"amount\":1234,\"currency\":\"USD\",\"confirm\":false}"
psql -c "begin; select attempt_id from payment_attempt where payment_id='$PAY' for update; select pg_sleep(30); rollback;" &
sleep 1
curl -s -X POST $R/payments/$PAY/confirm "${H[@]}" -w ' HTTP %{http_code}\n' -d '{"payment_method":"card","payment_method_type":"credit",
  "payment_method_data":{"card":{"card_number":"4242424242424242","card_exp_month":"12","card_exp_year":"2035","card_holder_name":"Ada","card_cvc":"123"}}}' &
sleep 2   # the payment_attempt UPDATE is now waiting on the lock; the payment_intent UPDATE has committed
psql -c "select pg_cancel_backend(pid) from pg_stat_activity where wait_event_type='Lock' and query ilike 'UPDATE \"payment_attempt\"%'"
wait
psql -c "select i.status, a.status, a.connector, a.payment_method from payment_intent i
         join payment_attempt a on a.attempt_id = i.active_attempt_id where i.payment_id='$PAY'"
curl -s "$R/payments/$PAY?force_sync=true" "${H[@]}" -w ' HTTP %{http_code}\n'
curl -s -X POST $R/payments/$PAY/cancel "${H[@]}" -d '{"cancellation_reason":"requested_by_customer"}' -w ' HTTP %{http_code}\n'
```

Observed:

```
{"error":{"type":"api","message":"Something went wrong","code":"HE_00"}} HTTP 500        # the confirm
 processing | payment_method_awaited |  |                                                # intent | attempt | connector | pm
{"error":{"type":"invalid_request","message":"No eligible connector was found for the current payment method configuration","code":"IR_39"}} HTTP 400
{"error":{"type":"invalid_request","message":"You cannot cancel this payment because it has status processing","code":"IR_16"}} HTTP 400
```

(confirm and update give the same IR_16; router log: `euclid: static-routing returned empty
connectors, falling back`, then `BadRequest … error_identifier: 39`.)

## Details

* Antithesis run: [`8f5054dd299cbc016f259a21717112e8-68-0`](https://orbitinghail.antithesis.com/run?run_id=8f5054dd299cbc016f259a21717112e8-68-0)
* Input hash: `-886919263187942640` (also `6665179115475223309`, `-2853780334474228108`)
* vtime: `808.3564`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

In the run: `pay_ant_000162` (Postgres-only merchant) was created without a payment method at
about vtime 400. Its card confirm on router2 at ~406.97 timed out on the client; router2's
database pool was starved by a Postgres CPU throttle and network clogs (it logged
`Timed out in bb8` at 417.27 and several 500s between 419.7 and 433.1). Every later cancel,
update and sync attempt during the faults timed out. After faults stopped (561.95), the
eventually's `GET /payments/pay_ant_000162?force_sync=true` on router2 at 808.37 ran connector
routing (`euclid: static-routing returned empty connectors, falling back`) and returned
`400 IR_39`. The same symptom appeared earlier in a local fault-injection run (a confirm that
timed out on a faulted router, for a payment created without a payment method).

Known status: no matching public report found (searched juspay/hyperswitch issues and PRs).
