# Payment retrieve returns 404 "Payment does not exist" when listing the payment's refunds, disputes, captures or authorizations hits a transient storage error

`an acknowledged payment is never lost`

`get_tracker_for_sync` in `crates/router/src/core/payments/operations/payment_status.rs` (v1,
`GET /payments/{payment_id}` and the sync flows) finds the payment intent and attempt and maps
only a not-found result to `PaymentNotFound` (`to_not_found_response`). It then loads the
payment's related records and maps **every** error from those to `PaymentNotFound` with
`change_context`:

```rust
let refunds = db
    .find_refund_by_payment_id_processor_merchant_id(&payment_id, ..)
    .await
    .change_context(errors::ApiErrorResponse::PaymentNotFound)   // also: attempts (expand_attempts),
    ...                                                          // captures, authorizations, disputes
```

So when Redis or Postgres fails during one of those queries (a Redis restart or failover, a
dropped connection, a pool timeout), the router answers an existing, previously acknowledged
payment with

```
HTTP 404 {"error":{"type":"invalid_request","message":"Payment does not exist in our records","code":"HE_02"}}
```

instead of a 5xx. A 404 is a definitive answer: clients and reconciliation jobs that treat it as
"this payment was never created" can recreate, abandon or mis-account a payment that exists
(and may have been charged). The same `change_context(PaymentNotFound)` pattern appears in
other payment operations (28 occurrences under `crates/router/src/core/payments/operations/`,
against 92 uses of `to_not_found_response(PaymentNotFound)`).

Fix direction: use `to_not_found_response(PaymentNotFound)` (or a 5xx mapping) so that only a
real not-found becomes 404; an empty refund/dispute/capture list is already `Ok(vec![])`.

## Reproduction

Deterministic, by making one of the secondary queries fail (any merchant; here a KV-mode one):

```bash
H=(-H "api-key: $KEY" -H 'Content-Type: application/json')
PID=$(curl -s -X POST $R/payments "${H[@]}" -d '{"amount":1000,"currency":"USD","confirm":false}' | jq -r .payment_id)
curl -s $R/payments/$PID "${H[@]}" | jq -c '{payment_id, status}'
psql -c "alter table dispute rename to dispute_unavailable;"      # the dispute query now errors
curl -s $R/payments/$PID "${H[@]}" -w ' HTTP %{http_code}\n'
psql -c "alter table dispute_unavailable rename to dispute;"
```

Observed:

```
{"payment_id":"pay_OAGB0n8lOmYIpQgaGJrz","status":"requires_payment_method"}
{"error":{"type":"invalid_request","message":"Payment does not exist in our records","code":"HE_02"}} HTTP 404
```

The realistic trigger, Redis going away mid-request: retrieving one KV-mode payment in a loop
while `docker stop redis` runs gave one `404 HE_02` in two of four attempts (one client polling
every 0.25 s; then three trials with six clients in a loop), the other responses being 200 before
the stop and 500 after it. Router debug log for the 404: the intent and attempt HGETs
succeeded, the dispute HSCAN failed, and the 404 followed:

```
[GET_HASH_FIELD] key=payment_..._pay_jNKrR6dbhbrmC47cvoJv field=pi_pay_jNKrR6dbhbrmC47cvoJv   status=success
[GET_HASH_FIELD] key=payment_..._pay_jNKrR6dbhbrmC47cvoJv field=pa_pay_jNKrR6dbhbrmC47cvoJv_1 status=success
WARN Ignoring non-message push kind {"kind":"Disconnection"}
ERROR [FIND_DISPUTES_BY_PROCESSOR_MERCHANT_ID_PAYMENT_ID] Failed to get hash field in Redis ╰─▶ broken pipe
WARN  error_response: NotFound(ApiError { sub_code: "HE", error_identifier: 2, error_message: "Payment does not exist in our records" })
```

## Details

* Antithesis run: [`763b16010e2aadeea21a1444983bee17-68-0`](https://orbitinghail.antithesis.com/run?run_id=763b16010e2aadeea21a1444983bee17-68-0)
* Input hash: `1648969986969104573`
* vtime: `190.29348327429034`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

In the run: `pay_ant_000112` (KV merchant) was created and acknowledged 20.7 s earlier and last
written 1.6 s earlier. A fault stopped Redis at vtime 189.67 (container died at 190.06); router1
returned 500 `HE_00` to the requests that needed a Redis lock at 189.89, and at 190.29 answered
`GET /payments/pay_ant_000112` with `404 HE_02 Payment does not exist in our records`.

The same run also shows the Postgres variant (input hash `7019518810904931764`, vtime
`419.3562`): `pay_ant_000374`, on a Postgres-only merchant, created and acknowledged 9.4 s earlier;
a fault stopped Postgres at vtime 419.17 and 0.19 s later router1 answered its retrieve with
`404 HE_02 Payment does not exist in our records`.

Known status: no matching public report found (searched juspay/hyperswitch issues and PRs).
