# Router can't start while Superposition is unreachable, despite `superposition.backup_file_path`

The `[superposition]` config documents `backup_file_path` as the fallback that keeps the
router running when the Superposition service is down:

> Used when the Superposition HTTP service is unavailable. If set, the client will fall back
> to reading configuration from this file instead of failing completely. This ensures
> graceful degradation during network outages or service disruptions.

With the service unreachable the router panics during startup instead
(`crates/router/src/routes/app.rs`, `get_superposition_client(..).expect("Failed to
initialize superposition client")`):

```
Failed to initialize superposition client: Failed to initialize Superposition client: Failed to create Superposition client
├─▶ Failed to initialize Superposition client: Failed to initialize Superposition provider
╰─▶ Configuration error: Primary experiment fetch failed and no fallback configured supporting experiments: Network error: Failed to list experiments: dispatch failure
```

`SuperpositionClient::new` (`crates/external_services/src/superposition.rs`) builds a
`LocalResolutionProvider` with the HTTP source as primary and a `FileDataSource` as fallback.
In `superposition_provider` 0.120.1, `LocalResolutionProvider::init` falls back to the file
for configs, but then fetches experiments "best-effort" and returns an error when the primary
experiment fetch fails and the fallback `supports_experiments()` is false, which
`FileDataSource` always is. So init fails whenever the HTTP source is down, and the file
fallback never takes effect at startup. The scheduler builds the same `AppState`, so it is
affected too.

Impact: any router or scheduler restart (deploy, crash, OOM, node loss) during a
Superposition outage leaves that instance down until Superposition is back, which is the
situation the backup file is meant to cover.

## Reproduction

Start the router with `[superposition] endpoint` pointing at an address with nothing
listening and `backup_file_path` pointing at `config/superposition_seed.toml`:

```bash
ROUTER__SUPERPOSITION__ENDPOINT=http://127.0.0.1:1 \
ROUTER__SUPERPOSITION__BACKUP_FILE_PATH=config/superposition_seed.toml \
  ./router -f config/docker_compose.toml
```

The process logs `LocalResolutionProvider: primary config fetch failed`, `primary
experiment fetch failed`, then panics with the message above and exits with status 101.

## Details

* Found while bringing up the Antithesis workload (`antithesis/payments`): routers exited
  at startup until a Superposition server was added to the deployment.
* Version: d09c160698ca4e3f01b9aa11cf39230aa4aa1105, `superposition_provider` 0.120.1
* Known status: no matching public report found (searched PRs for superposition fallback).
