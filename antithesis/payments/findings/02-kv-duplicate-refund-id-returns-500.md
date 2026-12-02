# KV mode: a duplicate `refund_id` returns HTTP 500 instead of "Duplicate refund request"

For a merchant in `RedisKv` storage mode, `POST /refunds` with a merchant-supplied
`refund_id` that an existing refund already uses fails with
`500 {"error":{"type":"api","code":"HE_00","message":"Something went wrong"}}`. A
Postgres-only merchant gets the intended
`400 {"error":{"code":"HE_01","message":"Duplicate refund request. Refund already attempted with the refund ID"}}`.

The KV branch of `insert_refund` (`crates/router/src/db/refund.rs`, kv_store `storage`
module, v1) inserts the refund's reverse lookups, including
`ref_ref_id_<merchant>_<refund_id>`, before the refund itself. For a duplicate id the
reverse-lookup `SetNx` fails its unique-constraint check (`check_for_constraints`,
`crates/storage_impl/src/lib.rs`, "Failed to add members to set in Redis"), and that error
propagates as a generic storage/Redis failure instead of
`StorageError::DuplicateValue`, so refunds core never maps it to `DuplicateRefundRequest`.

A 500 tells the client the outcome is unknown, so a client that retries a refund with the
same idempotency-style `refund_id` (exactly what merchant-supplied ids are for) gets a 500
on every retry and can't tell that the refund already exists.

## Reproduction

Same setup as any dummy-connector merchant (see `01-...` for the account/connector calls);
`KV=1` enables KV mode, `KV=0` leaves the merchant Postgres-only.

```bash
PID=$(curl -sS -H 'Content-Type: application/json' -H "api-key: $KEY" -X POST "$R/payments" \
  -d '{"amount":1000,"currency":"USD","confirm":true,"payment_method":"card","payment_method_type":"credit","payment_method_data":{"card":{"card_number":"4111111111111111","card_exp_month":"10","card_exp_year":"35","card_holder_name":"Ada","card_cvc":"123"}}}' | jq -r .payment_id)
for amt in 100 200; do
  curl -sS -w ' HTTP %{http_code}\n' -H 'Content-Type: application/json' -H "api-key: $KEY" -X POST "$R/refunds" \
    -d "{\"payment_id\":\"$PID\",\"refund_id\":\"dup_ref_1\",\"amount\":$amt}"
done
```

KV merchant:

```
{"refund_id":"dup_ref_1",...,"amount":100,...,"status":"succeeded",...} HTTP 200
{"error":{"type":"api","message":"Something went wrong","code":"HE_00"}} HTTP 500
```

Postgres-only merchant:

```
{"refund_id":"dup_ref_1",...,"amount":100,...,"status":"succeeded",...} HTTP 200
{"error":{"type":"invalid_request","message":"Duplicate refund request. Refund already attempted with the refund ID","code":"HE_01"}} HTTP 400
```

## Details

* Found by the Antithesis workload's local smoke run (`antithesis/payments`): refund creates
  returned 500 with no faults injected; confirmed by the reproduction above.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: no matching public report found (GitHub issues are disabled; searched PRs).
  #5282 fixed duplicate `refund_id` handling earlier; this is the KV path.
