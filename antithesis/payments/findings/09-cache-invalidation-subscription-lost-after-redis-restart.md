# After a short Redis restart, routers stay up but never resubscribe to cache invalidations; revoked API keys and config changes go stale on every router

`once faults stop, every router rejects revoked API keys` / `a revoked API key is rejected by every router`

Each router keeps in-memory (moka) copies of API keys, merchant accounts, connector accounts,
routing and config, and drops them when an invalidation arrives on the Redis pub/sub channel
`hyperswitch_invalidate` (`storage_impl/src/redis/pub_sub.rs`). The subscriber is a redis-rs
`ConnectionManager` built with `set_automatic_resubscription()` and a push sender
(`SubscriberClient::create_standalone_backend`, `crates/redis_interface/src/module/redis_rs.rs`).

If Redis restarts (or fails over) and is back within `max_failure_threshold_seconds` (5 s), the
router does not shut down, its command connections reconnect, but **the subscriber never
resubscribes**: `PUBSUB NUMSUB hyperswitch_invalidate` stays at 0 for as long as the process
lives, and nothing is logged. A `CLIENT KILL TYPE pubsub` with Redis still up does resubscribe,
so the likely cause is that the manager's bounded reconnect attempts run out while the server
is down, and since the subscriber connection never issues another command it is never
reconnected.

From then on every invalidation is silently dropped by every affected router:
`publish_and_redact` still deletes the Redis copy and `PUBLISH`es to zero subscribers, but each
router keeps serving its in-memory copy until it expires (accounts cache TTL 1800 s; a hot entry
stays until TTL). Concretely:

* a revoked API key keeps authenticating on every router that had it cached (for up to 30 min
  per key, for every revocation after the Redis restart, until the routers restart);
* merchant/connector/profile/routing updates (e.g. disabling a connector, rotating connector
  credentials) are not seen by routers that cached the old value.

Restarting the routers restores the subscription. Before this, the only signal was that
`PUBLISH` returns 0 receivers, which `publish_and_redact` ignores.

## Reproduction

Two routers, Redis, Postgres. Cache a key on both routers, restart Redis for about a second,
revoke the key, and use it again.

```bash
K=$(curl -s -X POST $R1/api_keys/$M "${ADMIN[@]}" -H 'Content-Type: application/json' \
      -d '{"name":"rk","expiration":"2069-09-23T01:02:03.000Z"}')
key=$(echo "$K" | jq -r .api_key); id=$(echo "$K" | jq -r .key_id)
for r in $R1 $R2; do curl -s -o /dev/null -w "%{http_code} " "$r/payments/list?limit=1" -H "api-key: $key"; done; echo
redis-cli PUBSUB NUMSUB hyperswitch_invalidate          # -> 2
docker stop -t 1 redis; sleep 1; docker start redis      # shorter than max_failure_threshold_seconds
sleep 30
redis-cli PUBSUB NUMSUB hyperswitch_invalidate          # -> 0, and stays 0
curl -s -X DELETE "$R2/api_keys/$M/$id" "${ADMIN[@]}"    # {"revoked":true}
sleep 3
for r in $R1 $R2; do curl -s -o /dev/null -w "%{http_code} " "$r/payments/list?limit=1" -H "api-key: $key"; done; echo
```

Observed: the revoked key returns `200` on both routers (8 of 8 attempts), the routers never
restarted, and `PUBSUB NUMSUB hyperswitch_invalidate` was still 0 ninety seconds after Redis came
back. After `docker restart router1 router2` it is 2 again and revocations take effect.

## Details

* Found by the Antithesis workload's local fault-injection run (`scripts/local-chaos.sh`,
  seed 4): after faults stopped, 15 of 692 revoked API keys were still accepted by router1
  (router2, which had been restarted by a longer Redis outage, rejected all of them).
  Confirmed by the reproduction above.
* Antithesis run [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0):
  49 of 53 failing evaluations of `a revoked API key is rejected by every router` and
  `once faults stop, every router rejects revoked API keys` are this bug. E.g. input hash
  `5343929832982846677`: Redis stopped at vtime 37.05 and back at 43.56 (about 6.5 s), the routers
  logged "Redis unreachable for 4s (threshold: 5s), reconnecting" and stayed up without
  resubscribing (no `Subscribe` push after 10.7), a key revoked at 50.63 was still accepted by
  router1 at 62.97. Outages shorter than about 8 s leave routers up (the health check pings every
  4 s and shuts down at the first check past the 5 s threshold), and those are the ones that
  lose the subscription; another history had 223 revoked keys accepted by router1 after faults
  stopped.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105 (redis-rs backend, the default
  `redis-rs` feature)
* Known status: no matching public report found. Related but different: open PR #14912
  (listener stops after a broadcast lag), open PR #14981 (stale write-back, finding 07).
