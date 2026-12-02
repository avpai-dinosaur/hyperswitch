# A rejected amount update on a payment awaiting 3DS still changes its amount; the payment then succeeds for an amount the connector never charged

`a payment response has the amount it was created with` / `once faults stop, a succeeded payment was charged exactly its amount at the processor`

`POST /payments/{payment_id}` (update) is allowed while the payment is
`requires_customer_action` (`payment_update.rs`, `validate_payment_status_against_allowed_statuses`
includes `RequiresCustomerAction`), i.e. after the connector has already received the
authorization and is waiting for the customer's 3DS challenge.

The route runs `payments_core::<api_types::UpdatePostConfirm, ..>(.., PaymentUpdate, ..,
CallConnectorAction::Trigger, ..)`. In `PaymentUpdate::update_trackers` (v1), when the connector
does **not** want a post-confirm call (`should_call_connector_for_update_post_confirm` is
`false`, the default for every connector except Santander), the request's changes are
persisted immediately (`persist_payment_update_changes`): the intent's and attempt's `amount`
are rewritten. Payments core then still calls the connector's `UpdatePostConfirm` flow, which
these connectors don't implement, and the API returns
`400 CE_00 "IR_20: UpdatePostConfirm Flow is not implemented for this connector"`. The client
is told the update failed, but the new amount is already committed.

When the customer completes the challenge, the connector captures the **original** amount, the
sync marks the payment `succeeded` with the **new** `amount` and `amount_received`, and refunds
are validated against the new amount, so a merchant can refund more than was ever captured.

Expected: an update that the connector can't apply is rejected without side effects (or
amount updates are not allowed once the authorization is with the connector).

## Reproduction

Any merchant (KV or Postgres-only) with the `phonypay` dummy connector; card
`4000003800000446` makes the connector answer the authorization with a 3DS redirect.

```bash
H=(-H "api-key: $KEY" -H 'Content-Type: application/json')
CARD='{"card":{"card_number":"4000003800000446","card_exp_month":"10","card_exp_year":"35","card_holder_name":"Ada","card_cvc":"123"}}'
PID=$(curl -s -X POST $R/payments "${H[@]}" \
  -d '{"amount":1000,"currency":"USD","confirm":false,"authentication_type":"three_ds","return_url":"https://example.com"}' | jq -r .payment_id)
curl -s -X POST $R/payments/$PID/confirm "${H[@]}" \
  -d "{\"payment_method\":\"card\",\"payment_method_type\":\"credit\",\"payment_method_data\":$CARD}" | jq -c '{status, amount}'
curl -s -w ' HTTP %{http_code}\n' -X POST $R/payments/$PID "${H[@]}" -d '{"amount":1500}'
curl -s $R/payments/$PID "${H[@]}" | jq -c '{status, amount}'
# ...customer completes the 3DS challenge at the connector, then:
curl -s "$R/payments/$PID?force_sync=true" "${H[@]}" | jq -c '{status, amount, amount_received}'
curl -s -X POST $R/refunds "${H[@]}" -d "{\"payment_id\":\"$PID\",\"amount\":1500}" | jq -c '{status, amount}'
```

Observed (identical for a KV-mode and a Postgres-only merchant):

```
{"status":"requires_customer_action","amount":1000}
{"error":{"type":"connector","message":"IR_20: UpdatePostConfirm Flow is not implemented for this connector","code":"CE_00"}} HTTP 400
{"status":"requires_customer_action","amount":1500}                <- changed by the rejected update
{"status":"succeeded","amount":1500,"amount_received":1500}        <- connector authorized and charged 1000
{"status":"succeeded","amount":1500}                               <- refund of 1500 accepted
```

## Details

* Found by the Antithesis workload's local runs (`antithesis/payments`, no faults needed): the
  mock processor's ledger showed a charge of 10090 for a payment Hyperswitch reported as
  `succeeded` for 10094 after a rejected update; confirmed by the reproduction above.
* Money impact seen under local fault injection (`scripts/local-chaos.sh`, seed 5), Postgres-only
  merchant: `pay_ant_011640` was authorized and captured for 25339, a rejected update moved its
  amount to 25341, and refunds of 25339 and 1 were then accepted: 25340 refunded against a
  25339 capture (an over-refund at the processor), while a 23 refund was rejected only because
  it exceeded the bogus 25341.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: no matching public report found.
