# KV mode: refunds can exceed the captured amount once a payment's Redis entry has expired

`succeeded refunds never exceed the payment amount` / `refunds at the processor never exceed the charged amount`

For a merchant in `RedisKv` storage mode, refund creation validates the new amount against
the payment's existing refunds, which it reads with
`find_refund_by_processor_merchant_id_connector_transaction_id`
(`crates/router/src/db/refund.rs`, kv_store `storage` module, v1). In KV mode that function
HSCANs the payment's Redis hash for `pa_<attempt>_ref_*` fields and falls back to Postgres
**only when the scan finds nothing** (`db_utils::try_redis_get_else_try_database_get`,
`crates/storage_impl/src/utils.rs`).

The payment's hash expires `kv_config.ttl` after its last write (900 s by default). The next
refund after that is validated correctly (the scan is empty, so Postgres is read), but
inserting it recreates the hash with only that refund in it. Every refund validated while
the recreated hash lives sees only the refunds written since the expiry; older refunds,
which are only in Postgres, are not counted. `validate_refund_amount` then accepts amounts
that exceed `amount_captured`, and the connector is asked to refund them. The same
undercount also weakens `validate_maximum_refund_against_payment_attempt`.

Example (amounts in minor units, payment of 1000):

1. Refund 600 succeeds.
2. No write to the payment for longer than `kv_config.ttl`; the hash expires (the drainer
   has already copied the payment and refund to Postgres).
3. Refund 300 is validated against Postgres (600 + 300 ≤ 1000) and succeeds; the hash now
   holds only this refund.
4. Refund 700 is validated against the hash (300 + 700 ≤ 1000) and succeeds.

Postgres now has three `success` refunds totalling 1600 for a 1000 payment. A Postgres-only
merchant correctly rejects step 4 with "The refund amount exceeds the amount captured".

This is the normal shape of partial refunds spread over days (e.g. items returned in
separate shipments): any two refunds issued within one TTL window of each other, after an
earlier refund older than the TTL, can over-refund.

Other readers of the same KV-first, fallback-on-empty pattern for list-shaped lookups may
have the same blind spot; refund validation is the one with a money impact.

## Reproduction

Needs a running Hyperswitch with the drainer, the `phonypay` dummy connector pointed at a
processor that executes refunds (the built-in dummy connector works), and a short KV TTL
so the run takes seconds: `ROUTER__KV_CONFIG__TTL=15`.

```bash
#!/usr/bin/env bash
set -euo pipefail
R=${R:-http://localhost:8080}; ADMIN=${ADMIN:-test_admin}; TTL=${TTL:-15}; M=repro_kv_$RANDOM
j() { curl -sS -H 'Content-Type: application/json' "$@"; }
A=(-H "api-key: $ADMIN" -H "authorization: admin-api-key=$ADMIN")
ORG=$(j -X POST "$R/organization" "${A[@]}" -d '{"organization_name":"repro"}' | jq -r .organization_id)
PROFILE=$(j -X POST "$R/accounts" "${A[@]}" -d "{\"merchant_id\":\"$M\",\"merchant_name\":\"$M\",\"organization_id\":\"$ORG\",\"return_url\":\"https://example.com\",\"primary_business_details\":[{\"country\":\"US\",\"business\":\"default\"}]}" | jq -r .default_profile)
KEY=$(j -X POST "$R/api_keys/$M" "${A[@]}" -d '{"name":"repro","expiration":"2069-09-23T01:02:03.000Z"}' | jq -r .api_key)
j -X POST "$R/account/$M/connectors" -H "api-key: $KEY" -d "{\"connector_type\":\"payment_processor\",\"connector_name\":\"phonypay\",\"connector_account_details\":{\"auth_type\":\"HeaderKey\",\"api_key\":\"k\"},\"test_mode\":true,\"disabled\":false,\"profile_id\":\"$PROFILE\",\"payment_methods_enabled\":[{\"payment_method\":\"card\",\"payment_method_types\":[{\"payment_method_type\":\"credit\",\"minimum_amount\":1,\"maximum_amount\":68607706,\"recurring_enabled\":true,\"installment_payment_enabled\":true}]}]}" >/dev/null
j -X POST "$R/accounts/$M/kv" "${A[@]}" -d '{"kv_enabled":true}' >/dev/null
PID=$(j -X POST "$R/payments" -H "api-key: $KEY" -d '{"amount":1000,"currency":"USD","confirm":true,"payment_method":"card","payment_method_type":"credit","payment_method_data":{"card":{"card_number":"4111111111111111","card_exp_month":"10","card_exp_year":"35","card_holder_name":"Ada","card_cvc":"123"}}}' | jq -r .payment_id)
refund() { j -X POST "$R/refunds" -H "api-key: $KEY" -d "{\"payment_id\":\"$PID\",\"amount\":$1}" | jq -c '{amount, status, error: .error.message}'; }
echo "refund 600: $(refund 600)"
sleep $((TTL + 10))    # let the payment's Redis hash expire
echo "refund 300: $(refund 300)"
echo "refund 700: $(refund 700)"   # expected: rejected; actual: succeeded
```

Output (KV merchant):

```
refund 600: {"amount":600,"status":"succeeded","error":null}
refund 300: {"amount":300,"status":"succeeded","error":null}
refund 700: {"amount":700,"status":"succeeded","error":null}
```

```
        refund_id         |        payment_id        | refund_amount | refund_status
--------------------------+--------------------------+---------------+---------------
 ref_GiC52vful6LYTGZHHOEn | pay_pANw7FLj1OMCKDpkRoo8 |           700 | success
 ref_EPu4zPKqFPJUruWUZbZF | pay_pANw7FLj1OMCKDpkRoo8 |           300 | success
 ref_eWzh4d3rpNQsGO10xPQl | pay_pANw7FLj1OMCKDpkRoo8 |           600 | success
```

Without the `/kv` call (Postgres-only merchant) the third refund is rejected:
`"The refund amount exceeds the amount captured"`.

## Details

* Found while building the Antithesis workload (`antithesis/payments`), confirmed by the
  local reproduction above.
* Also hit by the workload itself under local fault injection (`scripts/local-chaos.sh`, seed 1,
  `kv_config.ttl` 180 s): `pay_ant_004871` (15276) got refunds of 16, 15256 and 6 (15278), and
  the mock processor's ledger recorded `pay_ant_000013` (10015) refunded 10016 over five
  refunds; both properties `succeeded refunds never exceed the payment amount` and
  `refunds at the processor never exceed the charged amount` failed.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: no matching public report. GitHub issues are disabled for the repo; open
  PR #13379 ("improve refund creation consistency", private tracker) and merged #14923
  (refund lock) address concurrent refunds, not this KV lookup. The private tracker those
  PRs reference couldn't be searched.
