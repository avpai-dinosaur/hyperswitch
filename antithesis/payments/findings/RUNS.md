# Antithesis runs for the payments workload

Task budget: 600 compute hours (whole task: runs + debugging sessions).
Task started: 2026-12-01.

| # | Run ID | Launched | Max hours | Purpose | Result | Hours used |
|---|--------|----------|-----------|---------|--------|------------|
| 4 | 8f5054dd299cbc016f259a21717112e8-68-0 | 2026-12-02 ~16:50 UTC (launch.sh, typed-param API fallback) | 192 | soak: 4 wall-clock hours, high_availability, driver+processor excluded | in progress | |
| 3 | 763b16010e2aadeea21a1444983bee17-68-0 | 2026-12-02 15:32 UTC (launch.sh, typed-param API fallback) | 48 | 1 wall-clock hour, fixed driver (0d749489), high_availability, driver+processor excluded | completed 16:41; fixed-driver failures all gone; new finding 12 (retrieve 404 on storage error); 06 stall again; instrumentation OK | ≤48 (usage pending) |
| 2 | 8b5786f45a5167bfb560f65363eda25b-68-0 | 2026-12-02 14:23 UTC (launch.sh, typed-param API fallback) | 48 | 1 wall-clock hour, high_availability, driver+processor excluded; driver b70d37cb (before triage fixes) | completed 15:31; 06 escalation (drainers never restart, drain stall), 08 list amounts, router on_error panic anomaly; instrumentation OK | 48.1 |
| 1 | 64587db1abdfb07af8386f42af7c69fa-68-0 | 2026-12-02 13:58 UTC (by the user, via launch.sh with flags commented out) | 16 (tenant default) | first smoke run; legacy faults, no fault exclusions | completed; findings 10, 11; evidence for 05, 06, 08 | 16.0 |

Committed so far: ≤304.1 h (run 1: 16.0; run 2: 48.1; run 3: ≤48; run 4: ≤192).
