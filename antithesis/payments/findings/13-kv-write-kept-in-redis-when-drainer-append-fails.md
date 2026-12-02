# KV mode: when the drainer-stream append fails, the write stays in Redis anyway; the API serves it as committed, then it silently reverts when the Redis entry expires

`a payment never leaves a terminal status`

For a `RedisKv` merchant, every insert and update goes through `kv_wrapper`
(`crates/storage_impl/src/redis/kv_store.rs`), which writes in two steps:

```rust
KvOperation::Hset(value, query) => {
    redis_conn.set_hash_fields(&key.into(), vec![value], Some(ttl.into())).await?;   // 1. object in Redis
    store.push_to_drainer_stream::<S>(query, partition_key).await?;                   // 2. XADD for Postgres
    Ok(KvResult::Hset(()))
}
```

(`HSetNx` for inserts and `SetNx` do the same.) If step 2 fails, the request fails with a 500,
but step 1 is not undone: the Redis hash holds the new state, with a fresh `kv_config.ttl`, and
nothing will ever write that state to Postgres. So:

* every read for the next `kv_config.ttl` (900 s by default) returns the "failed" write as the
  current state (reads are Redis-first), including terminal statuses, amounts, and for a failed
  insert the whole payment or refund;
* when the hash expires, reads fall back to Postgres and the write disappears: a status that was
  served as `cancelled`/`failed`/`succeeded` reverts to an earlier one, an object that was
  served disappears (404), and other writes made from the served state (refunds, captures) are
  validated against data that later vanishes.

Step 2 fails while step 1 succeeds in several realistic ways: the XADD itself fails (Redis
failover, timeout, OOM/`maxmemory` reject of a write, connection reset between the two
commands), or the Redis availability flag flips between the steps. `push_to_drainer_stream`
(`crates/storage_impl/src/kv_router_store.rs`) calls `self.get_redis_conn()?` again, which
returns `RedisConnectionError` as soon as `RedisConnectionPool::on_error` has marked Redis
unavailable, even if the write to Redis just succeeded. That path also returns before the
`Failed to add entry in drainer stream` log line, so nothing is logged.

Fix direction: make the hash write and the stream append atomic (one `MULTI`/`EXEC`, or a Lua
script, on the same connection), or roll back the hash write when the append fails; and reuse
the connection already obtained instead of re-checking availability between the two commands.

## Reproduction

KV-mode merchant (`POST /accounts/{id}/kv {"kv_enabled":true}`), drainer running. Make only the
append fail, with a Redis ACL that denies `XADD`:

```bash
H=(-H "api-key: $KEY" -H 'Content-Type: application/json')
PID=$(curl -s -X POST $R/payments "${H[@]}" -d '{"amount":1000,"currency":"USD","confirm":false}' | jq -r .payment_id)
sleep 8                                                    # drained: Postgres has the payment
redis-cli ACL SETUSER default -xadd
curl -s -X POST $R/payments/$PID/cancel "${H[@]}" -d '{"cancellation_reason":"requested_by_customer"}' -w ' HTTP %{http_code}\n'
redis-cli ACL SETUSER default +xadd
curl -s $R/payments/$PID "${H[@]}" | jq -c '{payment_id, status}'
psql -Atc "select status from payment_intent where payment_id='$PID'"
sleep 190                                                  # kv_config.ttl (180 s in this setup)
curl -s $R/payments/$PID "${H[@]}" | jq -c '{payment_id, status}'
```

Observed:

```
{"error":{"type":"api","message":"Something went wrong","code":"HE_00"}} HTTP 500
{"payment_id":"pay_DUYeT0qv5mGN3xooMms8","status":"cancelled"}                 # served for 3 minutes
requires_payment_method                                                        # Postgres
{"payment_id":"pay_DUYeT0qv5mGN3xooMms8","status":"requires_payment_method"}   # after the TTL
```

## Details

* Antithesis run: [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0)
* Input hash: `2176570185060212082`
* vtime: `206.24`
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105

In the run: router1 decided Redis was unreachable at vtime 24.61 ("Redis has been unreachable
for 8s (threshold: 5s), shutting down", which sets the availability flag to false) and kept
serving during its graceful shutdown. At 25.52 a KV update of `pay_ant_000005` (KV merchant)
wrote the payment's Redis hash and then failed the append with
`Failed to establish Redis connection` (`crates/storage_impl/src/redis.rs:64`); the workload's
marker `kv update written to redis but drainer stream append failed` fired for key
`payment_antkv_merchant_pay_ant_000005`. The driver then read the payment as `failed`. The
drainers were healthy and drained everything else; 180.7 s after that write (TTL 180 s), at
206.24, the payment read back as `processing`, the state Postgres had. Across the run the
update and insert variants of the marker fired in 78 and 176 router processes.

Known status: no matching public report found (searched juspay/hyperswitch issues and PRs).
