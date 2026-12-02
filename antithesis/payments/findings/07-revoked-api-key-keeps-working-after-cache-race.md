# A revoked API key can keep authenticating on every router for up to ~1 hour (stale cache write-back)

`a revoked API key is rejected by every router`

API key authentication looks keys up with `find_api_key_by_hash_optional`
(`crates/router/src/db/api_keys.rs`), which goes through
`cache::get_or_populate_in_memory_redis` (`crates/storage_impl/src/redis/cache.rs`): moka in
memory, then a Redis cache entry, then Postgres. On a miss it reads Postgres and writes the
result to Redis (TTL = 2 × the accounts cache TTL, i.e. ~3600 s plus jitter) and to memory.

`revoke_api_key` deletes the key in Postgres and then, through `publish_and_redact`, deletes the
Redis cache entry and publishes an invalidation for the in-memory caches. A request that missed
the cache and read the key from Postgres just before the revocation commits can finish its
populate after the revocation's delete-and-publish, and writes the now-revoked key back into
Redis and its own memory. From then on every router that misses in memory re-reads the stale
Redis entry, and the revoked key authenticates everywhere until the Redis entry expires
(about an hour), plus up to the in-memory TTL (30 min) on routers that loaded it near the end.

This is the stale write-back race that open PR **#14981** ("fix(cache): cache invalidation race
condition") addresses; this report adds a concrete, security-relevant consequence: a revoked
credential stays valid for up to about an hour. Any value cached the same way (merchant
accounts, connector accounts, configs) can be resurrected the same way after an update.

## Reproduction

Two routers sharing Redis and Postgres. For N fresh keys: send three requests with the key to
router2 while revoking it through router1, then check the key 3 s later.

```bash
for i in $(seq 1 300); do
  K=$(curl -s -X POST $R1/api_keys/$M -H "api-key: $ADMIN" -H "authorization: admin-api-key=$ADMIN" \
        -H 'Content-Type: application/json' -d '{"name":"race","expiration":"2069-09-23T01:02:03.000Z"}')
  key=$(echo "$K" | jq -r .api_key); id=$(echo "$K" | jq -r .key_id)
  for n in 1 2 3; do curl -s -o /dev/null "$R2/payments/list?limit=1" -H "api-key: $key" & done
  curl -s -X DELETE "$R1/api_keys/$M/$id" -H "api-key: $ADMIN" -H "authorization: admin-api-key=$ADMIN" >/dev/null
  wait; echo "$key" >> keys
done
sleep 3
while read key; do   # any 200 here is a revoked key that still works
  for r in $R1 $R2; do curl -s -o /dev/null -w "%{http_code} " "$r/payments/list?limit=1" -H "api-key: $key"; done; echo
done < keys | grep 200
```

About one key in a few hundred loses the race. One such key, after `DELETE` returned
`{"revoked":true}` and the row was gone from `api_keys`, kept working on both routers:

```
05:26:19 router1=200 router2=200
05:31:19 router1=200 router2=200
05:36:19 router1=200 router2=200      (11 minutes after revocation)
```

## Details

* Found by the Antithesis workload's local fault-injection run (`scripts/local-chaos.sh`,
  seed 3): 38.7 s after a revocation was acknowledged, router2 still accepted the key.
  Confirmed by the reproduction above (no faults needed; the race is between a cache miss and
  the revocation).
* Antithesis run [`8b5786f45a5167bfb560f65363eda25b-68-0`](https://orbitinghail.antithesis.com/run?run_id=8b5786f45a5167bfb560f65363eda25b-68-0),
  input hash `-3082832186126055446` (also `-1680708106369819342`): key `prd_o5fxXI3MuovIwRokhfGR`'s
  first uses were slow cache populates under network faults (lock timeouts at vtime 13.0 and
  17.0), its revoke was acknowledged at 22.34 with no Redis restart in the timeline, and after
  faults stopped (48.80) both freshly restarted routers, with live invalidation subscriptions and
  empty in-memory caches, accepted it at 55.52: the stale entry was in Redis.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105
* Known status: matches open PR #14981 (not merged at this version). Related open PR #14912
  (invalidation listener stops after a broadcast lag) can make the same symptom last for the
  process lifetime on one router.
