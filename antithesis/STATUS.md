# Status / blockers

## BLOCKER (2026-12-02 03:48 UTC): every Antithesis launch is rejected

`snouty launch` returns `Error: the Antithesis API rejected the request — Note: Request
validation failed.` (HTTP 400 from the tenant, trace id e.g. `f56e98f050a7fb75230b86bc0efa7907`)
for every request, including a trivial one-container config, with any parameters.
`snouty doctor` passes. The last run anyone launched on the tenant was at 02:46 UTC
(`8ba0943d…`, influxdb3-core). No compute hours have been spent on this task.

What I ruled out: compose anchors, a public `redis` image, test templates in two containers,
image sizes (now ~5 GB total), report recipients, tier/setup-timeout, VCS params. A trivial
config fails the same way, so the cause is on the tenant/API side (for example a compute cap
or permission), not the workload.

**Needs you:** check the tenant's compute cap / launch permissions, or contact
<support@antithesis.com> with the trace id above. I retry the launch periodically; meanwhile I'm
testing locally with a fault injector (`payments/scripts/local-chaos.sh`).
