# Fleet evidence gate: thresholds

Status: thresholds set by the operator on 1 December 2026. They are frozen
from the commit that puts this file on `main`. No trial may run before that
commit, and no threshold may change after it.

## What this gate decides

Whether the fleet work units of ADR 0005 (`docs/0005-fleet-work-units.md`)
meet the ADR's own goals on one live workload. The result decides whether any
item under "Frozen until the measurement is in" in `.dgov/governor.md` can be
unfrozen.

## Frozen inputs

- Workload: Ucayali HLS 30-day. T18MVS, 1 to 30 July 2025, eight dates, 32
  pinned HLS S30 v2 assets on Planetary Computer, bands B03, B04, B8A and
  Fmask, native 333 x 332 grid.
- Harness: `bench/units_scaling.py`, release binary, HTTP trace on.
- Code: the `main` commit that contains ADR 0005. Record its hash and the
  binary's SHA-256 in the results.
- A changed ETag on any asset invalidates the session.

## Earlier measurements, for orientation only

From `docs/stack-review/hls-river-http16.md` and `hls-river-parallel16.md`
(28 October 2026, one process, laptop link). These are not thresholds: that
workflow also encoded and analysed, and it predates first-use batching.

| Quantity | Value |
|---|---|
| Requests | 270: 96 HEAD, 32 header GET, 142 payload GET |
| Payload bytes | 13,810,214 |
| Header bytes | 262,144 |
| Wall time, HTTP ceiling 4 | 12.30 s median |
| Wall time, HTTP ceiling 16 | 5.06 to 5.16 s median |
| Peak process-tree RSS | 209 MiB |

Two consequences for this gate:

- The job is 13.2 MiB in about 5 seconds. It is bound by request latency, not
  bandwidth, so it can run from a laptop.
- Raising the HTTP ceiling from 4 to 16 in one process cut wall time 58%.
  Concurrency alone changes the result, so wall-time thresholds below compare
  configurations at a stated total concurrency.

## Configurations

All thresholds are ratios against `unsplit` measured in the same session.
No absolute wall-time threshold is used.

| Name | Role |
|---|---|
| `unsplit` | Reference: one process, `tile-ripper stream` |
| `units-g20-w1-stream` | 20 units, one long-lived worker |
| `units-g20-w4-stream` | 20 units, four workers |
| `units-g20-w16-stream` | 20 units, sixteen workers |

Other configurations in the harness may run and are reported as exploratory.
They do not gate.

## Hard gates

Any failure is a NO-GO regardless of the thresholds below.

- H1. Every unit configuration delivers arrays identical to `unsplit`, sample
  for sample.
- H2. No unit fails. No payload request ends in 429 or 5xx after retries.
- H3. Workers issue zero HEAD requests and zero header GETs.
- H4. No signed URL, query string or credential appears in any unit file,
  receipt or trace.

## Thresholds

Goal 1, close to the fetch-only floor:

| Id | Measure | Threshold |
|---|---|---|
| T1 | Worker payload GETs / `unsplit` payload GETs | <= 1.15 |
| T2 | Worker bytes received / selected compressed payload | <= 1.02 |
| T3 | Signing requests per session | <= workers x containers |
| T4 | Driver plus worker requests / `unsplit` requests | <= 1.10 |

T1 allows for strips cutting some coalesced tile groups. T2 is the `unsplit`
ratio from 28 October (1.019); workers carry their header pages, so they should
sit below it.

Goal 2, bounded memory per worker:

| Id | Measure | Threshold |
|---|---|---|
| T5 | Peak RSS of any worker process | <= 256 MiB |
| T6 | Peak worker RSS at w16 / at w1 | <= 1.10 |

One job size cannot show that memory is independent of job size. T6 shows only
that it is independent of worker count.

Goal 3, scales by adding stateless workers:

| Id | Measure | Threshold |
|---|---|---|
| T7 | Total wall, w1 / `unsplit` | <= 1.25 |
| T8 | Workers wall, w4 / w1 | <= 0.60 |
| T9 | Workers wall, w16 / w4 | <= 1.00 |

T7 bounds the cost of splitting. T8 asks four workers to finish in at most 60%
of one worker's time. T9 asks only that sixteen workers are no slower than
four: on a 5-second job, process start and signing may leave nothing more to
gain, and that outcome is recorded, not failed.

Total HTTP concurrency is recorded, not controlled (decided 1 December 2026).
`tile-ripper run` has no concurrency option, so sixteen workers may issue up
to sixteen times the concurrent requests of one. No per-worker ceiling is
added for this gate. Each run reports its peak concurrent requests, counted
from the start and end events of every process's HTTP trace, and T8 and T9 are
reported beside those peaks. A T8 or T9 pass is evidence that more workers
finish sooner. It is not evidence that workers beat one process at the same
concurrency.

The harness does not compute that peak yet. It must before the first trial.

Goal 4, embeds as a library:

- T10. The Python binding, run on the same 20 units, yields arrays identical to
  the CLI workers. Pass or fail.

## Statistical protocol

From `study/04-benchmarks.md` section 8.

- 10 trials per configuration per session, interleaved and order-randomised.
- 2 sessions on different days and at different times of day.
- Report median and IQR. Each ratio is a ratio of medians with a bootstrap 95%
  confidence interval.
- A threshold passes in a session when the whole interval is on the passing
  side. An interval that straddles the threshold is "inconclusive".
- No trial is dropped after its result is seen. A session with a provider
  outage is repeated whole and the abandoned session is kept and reported.

Cost: 4 configurations x 10 trials x 2 sessions = 80 runs, roughly 25,000
requests to Planetary Computer in total at about 300 per run.

## Decision rule

- GO: H1 to H4 hold, and T1 to T8 and T10 pass in both sessions.
- NO-GO: any hard gate fails, or T1, T2 or T7 fails in either session.
- INCONCLUSIVE: anything else. Nothing is unfrozen. The report names the
  thresholds that did not resolve and what would resolve them.

GO does not unfreeze the list. It lets the operator unfreeze items one at a
time.

## Scope decisions

- Both sessions run from the operator's laptop. The job is bound by request
  latency, not bandwidth.
- This gate uses one job. No larger job of the same product is added. As a
  result, goal 2 is tested against worker count only, and goal 3 is tested on
  a job where fixed costs dominate. A GO from this gate does not show that
  memory is independent of job size or that scaling holds on larger jobs.

## Amendments

Recorded after the thresholds were frozen. No threshold, configuration,
protocol step or decision rule above changes.

### 2 December 2026

- An unscored smoke run, one trial of each of the four configurations, ran on
  2 December 2026 (`prototype-output/fleet-smoke-20261202`, gitignored). It
  was a check that the harness, receipts and scorer work on live data. It is
  not a session and is not scored. The changes below were made after seeing
  it, and the final report must say so.
- The harness now computes peak concurrent requests.
- Correction: `tile-ripper run` does have a concurrency setting. Every process
  reads `TILE_RIPPER_WORKERS` (default: CPU count, at most 2) and
  `TILE_RIPPER_PER_HOST` (default 4). In the smoke run `unsplit` therefore ran
  with at most 2 requests in flight and took 18.9 s, against 5.1 s in October
  at 16. From this amendment every process in a session, `unsplit`, driver
  and workers alike, runs with both set to 16, the October setting. Total
  concurrency still grows with the worker count and is still recorded, not
  controlled.
- In the smoke run the Planetary Computer signing service throttled sixteen
  self-signing workers (46 signing attempts, 30 answered 429, 107 s of worker
  wall time). ADR 0005 is amended so the driver hands its container grant to
  workers in a private file (ADR 0005, "Grant handoff"). Sessions run with
  that handoff. T3 is unchanged and still counts every signing attempt.

## Result

Decision: NO-GO, scored on 14 December 2026. T7 failed in both sessions. Every
other measure passed in both. Nothing in `.dgov/governor.md` is unfrozen.

Both sessions ran the configurations, protocol and thresholds above, with the
2 December amendments, which were made after the unscored smoke run. Inputs
were the same in both sessions:

- Code: `main` at `e9d5e4b77c775183fdb2f6ee28dd8b6a8cf6dc33`.
- Release binary SHA-256:
  `0976201efd513c2089c1f5596c10d8e5636e621f498c378fa1287fdd85f90f7f`.
- Request SHA-256:
  `aa5e903157c2abfa6689e738f603463d859ee93b2db79127c84cf63f92fbe127`.
- HTTP setting: 16 for every process.

| | Session 1 | Session 2 |
|---|---|---|
| Started (local) | 13 Dec 2026, 06:00 | 14 Dec 2026, 14:00 |
| Seed | 1797159622 | 1797274903 |
| Runs ok | 40 / 40 | 40 / 40 |
| H1 to H4 | hold | hold |
| T1 | 1.000 [1.000, 1.000], pass | 1.000 [1.000, 1.000], pass |
| T2 | 1.000 [1.000, 1.000], pass | 1.000 [1.000, 1.000], pass |
| T3 | 0 worker signing requests, pass | 0 worker signing requests, pass |
| T4 | 0.764 [0.764, 0.764], pass | 0.764 [0.764, 0.764], pass |
| T5 | 23.2 MiB, pass | 24.1 MiB, pass |
| T6 | 0.974 [0.965, 0.979], pass | 0.971 [0.964, 0.991], pass |
| **T7** | **3.246 [2.743, 3.881], fail** | **4.195 [3.589, 4.494], fail** |
| T8 | 0.344 [0.292, 0.392], pass | 0.313 [0.276, 0.349], pass |
| T9 | 0.694 [0.540, 0.941], pass | 0.492 [0.427, 0.651], pass |
| T10 | pass (20 units, 128 chunks) | pass (20 units, 128 chunks) |

T1, T2 and T4 are given for w1. The w4 and w16 values are the same in both
sessions.

Median total wall time, in seconds:

| | Session 1 | Session 2 |
|---|---|---|
| `unsplit` | 5.23 | 4.26 |
| w1 | 16.96 | 17.85 |
| w4 | 7.23 | 6.89 |
| w16 | 5.48 | 4.64 |

The median peak of concurrent requests was 16 for `unsplit`, 2 for w1, 8 for
w4 and 26 for w16.

Why T7 fails: a unit worker runs its units one after another. Within a unit,
the tiles of each asset are read one at a time, and a unit holds one or two
asset strips. So one worker has at most 2 requests in flight, while `unsplit`
runs one task per asset and keeps 16 in flight. T7 compares a worker that
reaches 2 with a process that reaches 16, and it measures that difference, not
the overhead of splitting.

In session 2, the w16 workers finished in a median 2.49 s against 4.26 s for
`unsplit`. Most of the w16 total wall time is the driver's work before the
workers start.

Changing how many requests a worker keeps in flight would change the system
under test. A new measurement of that would need its own gate, frozen before
its first trial. It cannot be a rerun of this one.

Results (gitignored):

- `prototype-output/fleet-session1-20261213`
- `prototype-output/fleet-session2-20261214`
- `prototype-output/fleet-gate-decision-20261214`
