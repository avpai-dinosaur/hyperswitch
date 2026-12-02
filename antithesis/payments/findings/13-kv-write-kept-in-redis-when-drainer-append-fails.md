# KV mode: when the drainer-stream append fails or is never sent, the write stays in Redis anyway; the API serves it as committed, then it silently reverts (or, for a new key, never reaches Postgres)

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

The same gap is hit before the append, too. `set_hash_field_if_not_exist`
(`crates/redis_interface/src/module/redis_rs/commands.rs`) sends `HSETNX` and then a separate
`EXPIRE`, and `kv_wrapper` only queues the `XADD` after both return. When Redis executes the
`HSETNX` but the router doesn't get the reply in time (`default_command_timeout`, 30 s: a paused
or overloaded router, a slow network), the call errors, so **neither the `EXPIRE` nor the
`XADD` is sent**. The object exists only in Redis, nothing is logged about the stream, and:

* later updates of that object are served from Redis and queued to the drainer as `UPDATE …
  WHERE attempt_id = …`, which match no row in Postgres and are dropped (the drainer treats 0
  affected rows as success);
* when the `HSETNX` created the hash key, the key gets no TTL at all: the object lives in Redis
  forever and never reaches Postgres (so it is also missing from list endpoints, which read
  Postgres);
* otherwise it disappears when the key's existing TTL runs out: a payment that was confirmed and
  charged at the processor then returns 404, and can no longer be refunded or synced.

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

Run [`8f5054dd299cbc016f259a21717112e8-68-0`](https://orbitinghail.antithesis.com/run?run_id=8f5054dd299cbc016f259a21717112e8-68-0),
input hash `-9217379747978558574`, vtime `127.9158` (`drainer update query matches a row in
postgres`), the reply-lost trigger: a create of `pay_ant_000010` (KV merchant) on router2
wrote the intent (hash, `EXPIRE`, stream entry) and then the attempt's `HSETNX`, which Redis
executed at ~50.16 (seen with `MONITOR` in a branch of the run), while router2 was paused for
31.75 s from 49.56. On resuming at 81.31 router2 returned 500: no `EXPIRE` (the key's TTL kept
following the intent's own `EXPIRE`) and no `XADD` for the attempt; Postgres had the intent and
no attempt row from then on (checked at 80.98, 83.07, 90.85, 99.14, 127.95), and
`GET /payments/list` logged `payment_attempts missing for payment_id pay_ant_000010`. At ~125.5 a
confirm read the attempt from Redis and charged it at the processor (`pp_00000065`); its attempt
`UPDATE` reached drainer1 at 127.92 and matched 0 rows. In the same branch `pay_ant_000014`'s
interrupted intent `HSETNX` left a Redis-only payment with TTL -1. Reproduced locally by
pointing a router at a TCP proxy that forwards the attempt's `HSETNX` but holds the replies for
35 s: the create returned 500 after 35 s, Redis had both fields with only the intent's TTL, the
stream and Postgres had no attempt, a later confirm charged the payment, the drainer's update
matched 0 rows, and after the hash expired `GET` returned `404 HE_02` while the list was empty.
Two other failures of the same property in that run (drainer2, input hashes
`1122486074713708274` and `-178685282293135342`) follow the append-failure variant above (the
`kv insert written to redis but drainer stream append failed` marker fired).

Known status: no matching public report found (searched juspay/hyperswitch issues and PRs).
