# A transient Redis/Postgres error during API-key authentication is returned as 401 "invalid API key"

`a new API key is accepted by every router`

`ApiKeyAuth::authenticate_and_fetch` (v1, `crates/router/src/services/authentication.rs`) looks
up the API key, then the merchant's key store:

```rust
let stored_api_key = state.store().find_api_key_by_hash_optional(hashed_api_key.into()).await
    .change_context(errors::ApiErrorResponse::InternalServerError)   // lookup failed -> 500
    .attach_printable("Failed to retrieve API key")?
    .ok_or(report!(errors::ApiErrorResponse::Unauthorized))           // no such key  -> 401
    ...
let key_store = state.session_state().accounts_store
    .get_merchant_key_store_by_merchant_id(&stored_api_key.merchant_id, &key_store_master_key).await
    .change_context(errors::ApiErrorResponse::Unauthorized)           // ANY error   -> 401
    .attach_printable("Failed to fetch merchant key store for the merchant id")?;
```

The key-store fetch goes through the accounts cache (`get_or_populate_in_memory_redis`), so when
the in-memory entry is cold and Redis or Postgres is unavailable or slow, the request fails with
`401 IR_01 "API key not provided or invalid API key used"` although the key is valid. The same
blanket `change_context(Unauthorized)` on the key-store fetch appears in the other auth
implementations in the file (lines ~661, 1014, 1100, 1481, 2003, 3033 at this version).

Clients treat 401 as "your credentials are wrong", not as retryable: an infrastructure blip
(Redis failover, Postgres restart, network partition) makes valid merchants' payment requests
fail permanently from the client's point of view, can trigger credential-rotation alerts, and
hides the real error. `to_not_found_response(Unauthorized)` (401 only for a missing key store,
5xx otherwise), as the merchant-account lookup a few lines below already does, would fix it.

## Reproduction

Two routers, Redis and Postgres; a merchant with an API key.

```bash
curl -s -o /dev/null -w '%{http_code}\n' "$R1/payments/list?limit=1" -H "api-key: $KEY"   # 200; caches the key + key store in redis
docker restart router2                                                                    # router2's in-memory cache is empty
redis-cli --scan --pattern '*merchant_key_store_*' | xargs redis-cli DEL                 # key store not in redis either
docker stop postgres                                                                      # key-store fetch must hit postgres
curl -s -w ' HTTP %{http_code}\n' "$R2/payments/list?limit=1" -H "api-key: $KEY"
docker start postgres; sleep 5
curl -s -o /dev/null -w '%{http_code}\n' "$R2/payments/list?limit=1" -H "api-key: $KEY"   # 200 again
```

Observed:

```
{"error":{"type":"invalid_request","message":"API key not provided or invalid API key used","code":"IR_01"}} HTTP 401
```

and `200` once Postgres is back. The expected response during the outage is a 5xx.

## Details

* Antithesis run: [`64587db1abdfb07af8386f42af7c69fa-68-0`](https://orbitinghail.antithesis.com/run?run_id=64587db1abdfb07af8386f42af7c69fa-68-0)
* Input hash: `-6698536148976285468`
* vtime: `193.67804120876826`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

In that timeline a network fault slowed router2↔Redis; router2's Redis health monitor marked Redis
unavailable ("Redis has been unreachable for 8s"), and a request with a key created moments earlier
got `401 IR_01`, logged as `Failed to fetch merchant key store for the merchant id` ←
`RedisError: Failed to establish Redis connection` (`storage_impl/src/redis/cache.rs`). A
revoke request 0.2 s later hit the same Redis error in admin auth and correctly got `500 HE_00`.

Also in run [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0):
3 valid creates got `401 IR_01` (input hashes `5892951530707744027`, `3690604292302121399`,
`-6576443182263951155`), each right after router1 logged "Redis has been unreachable for 8s …
shutting down" and kept serving during its graceful shutdown with every Redis call failing.

Known status: no matching public report found.
