# Near-exact startup admission for `dial9-sampling`

Status: proposed

## Glossary

| Term | Meaning |
|---|---|
| Pool | Processes that share one set of sampling dimensions. Admission, census, and trimming are per pool. |
| Arrival | One process startup that reaches the admission decision. |
| `T` | Target number of profilers per pool (`num_target_profilers`). |
| `N` | True number of live processes in the pool. |
| `N̂` | The roster's estimate of `N`, published by the leader from the census of the last completed window. |
| `p` | Today's startup probability, `min(1, T / N̂)`. |
| Inclusion probability (`π`) | The probability that a given process is admitted. Today `π = p`. |
| Expansion weight | `1/π`, written to trace metadata as `dial9.sampling.weight`. A profiler with weight 50 stands in for 50 processes in a fleet flamegraph. |
| Today's draw | The current independent admission: admit iff the process's hash is below `p · 2^64`. Every fallback in this design uses it. |
| Roster | `v3/pools/<pool>/roster.json`. Holds the leader lease, `N̂`, the census reporting cutoff, and any trim. |
| Leader, census | One elected process per pool lists each window's census reports and publishes `N̂` to the roster. |
| Profiler channel | Per-window reports written by every profiling process. The leader counts them to decide trims. |
| Trim | Random thinning that the leader publishes when the profiler count exceeds `T + ⌈3√T⌉` (the overshoot). It removes profilers and never adds them. |
| Window | The census period, one minute by default. |
| Admission ledger | The new per-pool object `admission-v1.json`, updated by each arrival with one conditional write. |
| Micro lock | That conditional write. A commit serializes the arrival with every other committed arrival. |
| Block | A run of consecutive arrivals in the ledger. Exactly one arrival per block is admitted. |
| `m` | Block length, about `N̂ / T`. Each arrival in a block has `π = 1/m`, so a profiler admitted from it has weight `m`. |
| `chosen` | The position in the block that is admitted, drawn uniformly from `[0, m)` when the block opens. |
| `K` | Rate gate threshold. Above about `K` arrivals per second, processes skip the ledger. |
| `d` | Read-to-commit time of a ledger update: one GET plus one conditional PUT. |
| `ε` | Headroom in the fill alternative: admit while fewer than `T + ε` profilers are live. |
| In-place restart | Each host stops its old process before starting the new one. |
| Surge deployment | New processes start before old ones stop. *Full*: the whole new fleet starts first, as in blue/green. *One at a time*: start one new process, then stop one old one. *Fast*: starts happen in parallel, and the rate gate catches them. *Slow*: starts are spread out below `K`. |

## Summary

Today every process in a pool makes an independent startup draw with probability
`p = T / N̂`, where `T` is `num_target_profilers` and `N̂` is the roster's
population estimate. The number of profilers is therefore binomial. With
`T = 4`, a full rolling restart ends with anywhere from 1 to 8 profilers (p5 to
p95), and about 1 deployment in 55 leaves the pool with **zero** profilers.
Trimming removes surplus profilers, but nothing can replace missing ones because
a process decides only at startup.

Most fleets restart slowly. When a pool's processes start at well under a few
per second, they can take a short **micro lock**, read shared admission state,
and make a coordinated decision instead of an independent one. This design adds
a per-pool **admission ledger**: one small object that arriving processes update
with a single conditional write. The conditional write is the lock.

Under the lock, the ledger groups consecutive arrivals into **blocks** of about
`N̂ / T` arrivals and admits exactly one arrival per block, at a uniformly random
position chosen when the block opens. This gives:

- a near-exact profiler count after any full restart: `T·N/N̂ ± 1`, which is
  `T ± 1` when the estimate is current. This holds for in-place, surge, and
  scale-out deployments alike. The p5–p95 range for `T = 4` shrinks from 1–8
  to 3–5;
- an exactly known inclusion probability for every process, so expansion
  weights and fleet flamegraphs keep their current meaning and need no
  analysis-side changes;
- graceful degradation: when arrivals are too fast, the lock is contended, or
  storage misbehaves, a process falls back to today's independent draw. The
  ledger can make the result more precise but can never make it worse than
  today.

Two rules that track live profilers were considered and rejected
([Rejected alternatives](#rejected-alternatives)):

- **Fill to `T + ε`:** admit while fewer than `T + ε` profilers are live.
- **Fill paired with recorded exits:** an arrival that replaces a recorded
  exit fills a vacancy, and any other arrival uses the block rule.

They make in-place restarts exact instead of `T ± 1`. In exchange, they need
an exact live-profiler set, a write on every exit, and cleanup of slots held by
crashed processes. Fill alone also ends with zero profilers after a slow full
surge.

## Problem

Admission today (`engine::prepare_using`) is:

1. GET `v3/pools/<pool>/roster.json`.
2. If it holds a fresh population estimate `N̂`, admit iff
   `hash(invocation, "admission") < (T / N̂) · 2^64`. Expansion weight is
   `N̂ / T`.
3. Otherwise (missing, unsettled, foreign, failed), create the roster or use
   `if_failed`.

Each process draws independently, so the profiler count after a full restart is
`Binomial(N, T / N̂)`, with standard deviation ≈ `√T`:

| `T` | p5 / p50 / p95 profilers after a restart | P(zero profilers) |
|---|---|---|
| 4  | 1 / 4 / 8   | ≈ 1.8% per deployment |
| 10 | 5 / 10 / 15 | ≈ 0 |

The relative error is largest exactly where the README recommends operating
(4–20 profilers). Trimming only acts above `T + ⌈3√T⌉` and only removes
profilers. An undershoot persists until the next deployment.

The census estimate `N̂` itself is much more precise than the binomial draw. Its
relative error is about `1/√(32T)`, roughly 9% at `T = 4`, which is ±0.35
profilers. The dominant error is the independent draw, not the population
estimate.

## Observed restart patterns

Restart traces from a large production service, about 90 traced hosts in each
of two regions over 14 days, support the slow-arrival assumption:

- Every deployment was an in-place rolling restart in batches.
  - In one region, a full deployment restarted about 10% of hosts every 11
    minutes and took about 2 hours.
  - In the other, it restarted 4 hosts every 2 to 2.5 hours and took about 4
    days.
- The peak arrival rate was 2 starts within 1 s, 3 within 10 s, and 7 within a
  minute. The median gap between starts was 25 s.
- On a restarting host, the new process started 1–2 s before the old one
  finished shutting down. Each restart is therefore a one-process surge, not a
  strict stop-then-start.
- There were no fleet-level surges. The one host replacement left a gap of
  about 2 hours between the old host's last trace and the new host's first.

Every arrival in these deployments would use the ledger. A pool that ends a
4-day deployment with zero profilers stays empty until the next deployment.

## Goals

- When processes in a pool start at a low rate, make the profiler count
  near-exact: `T ± 1` after a full restart, plus a contribution from the error
  in `N̂`.
- Hold for in-place (stop-then-start), surge (start-then-stop), and scale-out
  deployments.
- Keep every process's inclusion probability known exactly at startup, so
  expansion weights, trimming, and fleet flamegraph aggregation keep their
  current contract.
- Never be worse than today. Any ledger problem falls back to today's decision
  for that process.
- No new storage primitive, no new IAM permission, and no public API change.
- Bounded startup cost: at most one extra conditional PUT in the common case,
  inside the existing `startup_timeout`.

## Non-goals

- Exactness under bursty arrivals. Above the rate gate, processes use today's
  independent draw.
- Enabling profiling after startup. Missing profilers after scale-in or crashes
  are replaced only by future arrivals, as today.
- Changing bootstrap of a new pool (roster creator profiles, others use
  `if_failed`). See [Open questions](#open-questions).
- Changing the census, leader election, or report formats.

## Design

### Overview

```text
startup ─┬─ GET roster.json ───────────┐
         └─ GET admission-v1.json ─────┤   (concurrent)
                                       ▼
            fresh N̂ in roster?  ── no ──► today's path (unchanged)
                    │ yes
            ledger usable, rate below K, budget left?  ── no ──► today's draw
                    │ yes
            step(ledger) → (new ledger, admitted?, m)
            PUT admission-v1.json If-Match(etag)
              ├─ stored ───────────────► decision from the ledger, weight m
              ├─ precondition failed ──► one jittered retry, else today's draw
              └─ outcome unknown ──────► readback; still our revision? use it : today's draw
```

### The micro lock is a conditional write on the state

There is no separate lock object. The ledger itself is the lock. A process
reads it, computes the next state, and writes it back with `If-Match` on the
ETag it read, or `If-None-Match: *` when creating it. A commit means no other
arrival intervened, so the decision is serialized with every other committed
arrival. A precondition failure means another arrival won.

This shape is chosen over a mutex object with a lease:

- No process can die holding the lock, so a crash never stalls other
  arrivals until a lease expires.
- One write per arrival instead of acquire, update, and release.
- The `SamplingStore` contract already requires strong reads and atomic
  conditional writes (`WriteCondition::Matches` / `Absent`), so backends need
  no change.

The ledger is a separate object rather than a field in `roster.json`. The
roster's `LastModified` is the leader lease clock (`lease_deadline`). If every
arrival rewrote the roster, a dead leader's lease would never lapse, and
admissions would contend with leader passes.

### Ledger object

Key: `v3/pools/<pool>/admission-v1.json`, next to the roster. The schema
version is part of the key, so processes on different ledger schemas never
overwrite each other's blocks. Size is about 200 bytes.

```json
{
  "revision": "01JF…",
  "arrivals": 1834,
  "block": { "length": 50, "position": 17, "chosen": 31 },
  "last_writer": "01JF…",
  "last_at_ms": 1765000000000,
  "gap_ms": 2400
}
```

- `revision`: a fresh ULID on every write, so a body-derived ETag cannot suffer
  ABA (same rule as the roster).
- `arrivals`: monotonic count of committed arrivals. Used for diagnostics and
  for phase 2 trim deferral.
- `block`: the open block. `length` is `m`. `position` is the number of
  committed arrivals in this block. `chosen ∈ [0, m)` is the position that
  will be admitted.
- `last_writer`: the invocation that committed this revision. Used to
  reconcile an uncertain write.
- `last_at_ms`, `gap_ms`: the time of the last commit and an exponentially
  weighted mean of the gap between commits, with weight 1/4 on the newest gap.
  They drive the rate gate.

### Admission rule

Let `x = max(1, N̂ / T)`, using the arriving process's own target and the
roster's fresh estimate.

```text
step(ledger, x, id, now):
  revision = ulid()
  if ledger.block is absent
     or block.position == block.length                       # exhausted
     or block.length > 2·x or 2·block.length < x:            # stale size
      m     = floor(x) + Bernoulli(frac(x))                  # randomized rounding
      block = { length: m, position: 0,
                chosen: uniform[0, m) from hash(id, "admission-block", revision) }
  admitted = block.position == block.chosen
  weight   = block.length
  block.position += 1
  gap_ms      = (3·gap_ms + (now − last_at_ms)) / 4          # absent on the first commit
  last_at_ms  = now; last_writer = id; arrivals += 1
```

Properties:

- **Exactly one admission per completed block.** Over any run of `n`
  committed arrivals, admissions are `n / E[m]` ± 1, where the ±1 comes from
  the partial blocks at either end.
- **Equal, known inclusion probability.** A committed arrival at position `i`
  is admitted iff `chosen == i`. `chosen` is uniform on `[0, m)` and fixed
  before any arrival in the block, so `P(admitted | m) = 1/m` regardless of
  arrival order, host identity, or timing. Its startup probability is `1/m` and
  its expansion weight is `m`. This is the same quantity as today's `N̂ / T`,
  up to rounding.
- **A random position per block instead of every k-th arrival.** This avoids
  aliasing with periodic deployment orders, for example availability-zone
  round-robin with a period that divides `k`.
- **Early closure is safe.** Closing a block before `chosen` is reached lowers
  that block's count but not any arrival's inclusion probability:
  `P(chosen == i) = 1/m` for every position that was reached. The stale-size
  rule closes blocks sized from an old `N̂` or an old target. After a 10,000 →
  100 scale-in, a `T = 4` pool reverts to `m = 25` on the next arrival instead
  of waiting 2,500 arrivals.
- **`N̂ ≤ T` gives `m = 1`.** Every arrival is admitted, as today.

### Statistical invariants

These invariants carry today's unbiased weighting to ledger admissions. The
implementation must preserve them, and tests must cover them:

1. `chosen` is drawn from fresh per-block entropy when the block opens.
2. Whether a process attempts the CAS, retries, falls back, or closes a block
   early never depends on `chosen` or on whether the open block has already
   admitted.
3. A process acts on the decision recorded in the ledger state it committed,
   or else on today's draw. It never acts on a state it did not commit.

Under (1)–(3), every committed arrival has `π = 1/m`, and every fallback
arrival keeps today's `π = T / N̂`. The Horvitz–Thompson estimate behind fleet
flamegraphs stays unbiased process by process. Trims keep multiplying weights
by `1/survival`. The count variance drops because admissions within a block are
negatively correlated: exactly one per block.

### Startup sequence

`prepare_using` changes only on the branch where the roster yields a fresh
admission cutoff (today's `Roster` / `OutsideCutoff` reasons):

1. GET the roster and the ledger concurrently. The ledger read adds no latency
   on the critical path.
2. Skip the ledger and use today's draw if any of these hold:
   - the ledger read failed;
   - the rate gate is closed;
   - less than `ledger_min_budget` (proposed 200 ms) remains before the
     startup deadline.
3. Run `step` and PUT with `If-Match` (or `If-None-Match: *` if the ledger is
   absent). The PUT is bounded by the remaining startup deadline.
4. `Stored`: the decision is `admitted`, the startup probability is `1/m`, and
   the weight is `TraceWeights::new(pool, m)`.
5. `PreconditionFailed`: after 0–50 ms of jitter, do one GET + `step` + PUT if
   the budget remains. Otherwise use today's draw.
6. `WriteOutcomeUnknown`, `Unavailable`, or a deadline cancellation: one
   readback GET within the budget. If the ledger still carries the revision
   this process wrote, with `last_writer` set to its invocation, the write
   committed: use its decision. Otherwise use today's draw. If another arrival
   committed after the uncertain write, the process cannot tell whether its own
   write landed. In the worst case that block loses its one admission.
7. A malformed ledger is treated as absent: `step` opens a fresh block, and the
   CAS targets the malformed object's ETag. This is safe because the ledger
   holds no lease, and past arrivals' inclusion probabilities do not depend on
   it (early closure).

The decision is immutable after startup, as today. Nothing changes for the
background session, census reporting, or trimming.

### Rate gate: "fewer than K arrivals per second"

The ledger is worth using only when arrivals are sparse. Two mechanisms enforce
this without measuring rates out of band:

- **Contention.** A conflict means another arrival committed first. With
  Poisson arrivals at rate `λ` and a read-to-commit window `d` (about one S3
  round trip plus one PUT), P(conflict) ≈ `λ·d`. At `λ = 1/s` and
  `d ≈ 100 ms` that is about 10%, and about 1% after one retry.
- **Explicit gate.** Skip the CAS and use today's draw when
  `gap_ms < 1000 / K` and, by the reader's clock, `now − last_at_ms < 2 s`.
  The second condition reopens the gate once the ledger goes quiet, because
  gated processes do not write and `gap_ms` does not change while the gate is
  closed. The attempted write rate therefore stays near `K` even during a herd
  start. This protects the pool prefix from S3 throttling that would also slow
  roster reads. Clock skew only makes this advisory gate more or less
  permissive. It never affects correctness.

**Choosing `K`.** With one retry, a process falls back when both attempts
conflict, which happens with probability about `(λ·d)²`. Accepting a fallback
fraction `f` gives `K ≈ √f / d`. The proposed `K = 4/s` assumes `d ≈ 100 ms`
and `f` between 10% and 25%. It is a placeholder until `d` is measured
in-region. At `d = 200 ms` the same reasoning gives about 2/s.

Precision degrades smoothly as the fallback fraction rises. With `T = 4` the
standard deviation of the end-of-restart count is 0.53 with no fallback, 0.84
with 10% fallback, 1.14 with 25%, and 2.0 with 100%, which equals today.

### Interaction with census, leader, and trim

- **Census.** Unchanged. Every process still reports, and `N̂` still comes
  from the roster.
- **Leader.** Unchanged in phase 1. Arrivals never write `roster.json`.
- **Trim.** Unchanged in phase 1. There is an existing interaction that the
  ledger makes visible and can fix in phase 2. During a surge deployment, old
  and new profilers overlap, so the count is about `2T`. For
  `T ≥ 11`, `2T` exceeds `T + ⌈3√T⌉` and the leader trims old and new
  processes alike. Once the old processes exit, about `T/2` remain. The
  phase 2 fix: the leader reads the ledger and defers a trim while the
  `arrivals` delta over either of the last two completed windows exceeds the
  overshoot. The overlap drains on its own, and genuine overshoot is still
  trimmed one or two windows later.

## Expected precision

The table below comes from a simulation: `N = 200`, 4,000 trials per row, `N̂`
error drawn as `N(0, 1/√(32T))` per deployment, every arrival below the rate
gate, and clean exits. The fill-to-target rule assumes perfect, instant release
of slots on exit, which is its best case. The script is in the
[appendix](#appendix-simulation).

| T | Scenario | Rule | Profilers at end p5/p50/p95 | P(0 at end) | p5 low during | New-capacity share | Same hosts as before |
|---|---|---|---|---|---|---|---|
| 4 | in-place, same order | current (Bernoulli) | 1/4/8 | 1.7% | 0 | – | 2% |
| 4 | in-place, same order | ledger block | 3/4/5 | 0.0% | 2 | – | 2% |
| 4 | in-place, same order | fill-to-target | 4/4/4 | 0.0% | 4 | – | 100% |
| 4 | in-place, random order | current (Bernoulli) | 1/4/8 | 1.9% | 0 | – | 2% |
| 4 | in-place, random order | ledger block | 3/4/5 | 0.0% | 2 | – | 2% |
| 4 | in-place, random order | fill-to-target | 4/4/4 | 0.0% | 4 | – | 100% |
| 4 | surge (all new start, then old stop) | current (Bernoulli) | 1/4/8 | 1.9% | – | – | – |
| 4 | surge (all new start, then old stop) | ledger block | 3/4/5 | 0.0% | – | – | – |
| 4 | surge (all new start, then old stop) | fill-to-target | 0/0/0 | 100.0% | – | – | – |
| 4 | scale-out 2x | current (Bernoulli) | 4/8/13 | 0.0% | – | 50% | – |
| 4 | scale-out 2x | ledger block | 7/8/9 | 0.0% | – | 50% | – |
| 4 | scale-out 2x | fill-to-target | 4/4/4 | 0.0% | – | 0% | – |
| 10 | in-place, same order | current (Bernoulli) | 5/10/15 | 0.0% | 3 | – | 5% |
| 10 | in-place, same order | ledger block | 9/10/11 | 0.0% | 8 | – | 5% |
| 10 | in-place, same order | fill-to-target | 10/10/10 | 0.0% | 10 | – | 100% |
| 10 | in-place, random order | current (Bernoulli) | 5/10/15 | 0.0% | 3 | – | 5% |
| 10 | in-place, random order | ledger block | 9/10/11 | 0.0% | 6 | – | 5% |
| 10 | in-place, random order | fill-to-target | 10/10/10 | 0.0% | 10 | – | 100% |
| 10 | surge (all new start, then old stop) | current (Bernoulli) | 5/10/15 | 0.0% | – | – | – |
| 10 | surge (all new start, then old stop) | ledger block | 9/10/11 | 0.0% | – | – | – |
| 10 | surge (all new start, then old stop) | fill-to-target | 0/0/0 | 100.0% | – | – | – |
| 10 | scale-out 2x | current (Bernoulli) | 13/20/28 | 0.0% | – | 50% | – |
| 10 | scale-out 2x | ledger block | 19/20/21 | 0.0% | – | 50% | – |
| 10 | scale-out 2x | fill-to-target | 10/10/10 | 0.0% | – | 0% | – |

Notes on the table:

- "Exact" here means `T·N/N̂ ± 1`. What remains is the `N̂` error
  (about `1/√(32T)` relative) and block edges. A larger census budget would
  shrink the former independently of this design.
- Mid-restart dips ("p5 low during") come from old profilers whose hosts have
  not restarted yet. Those profilers were chosen by the previous deployment's
  blocks, which do not line up with the current one.
- In the scale-out rows, the count doubles because the target is per pool and
  `N̂` lags. Trimming brings it back to `T` once the census catches up, as
  today.

## Failure modes

| Condition | Behavior |
|---|---|
| Roster missing, unsettled, foreign, or unreadable | Unchanged. The ledger is not consulted. |
| Ledger GET fails or times out | Today's draw. |
| Ledger absent | First arrival creates it with `If-None-Match: *`. |
| Ledger malformed | Treated as absent: `step` opens a fresh block, and the CAS targets the malformed object's ETag. |
| CAS conflict | One jittered retry, then today's draw. |
| Rate gate closed | Today's draw, with no write. |
| PUT outcome unknown | Readback. If the ledger still carries this process's revision, use its decision. Otherwise, today's draw. A committed admission that the readback cannot confirm costs that block its profiler. This needs an uncertain write followed by another arrival's commit before the readback. |
| Startup budget nearly spent | Today's draw. |
| Ledger-admitted process crashes | The admission is spent, and the count is one lower until future arrivals. Same as today. |
| Scale-in or crashes with no later arrivals | The count falls in proportion. Profiling is never enabled late. Same as today. |
| Mixed library versions | Older processes ignore the ledger and use today's draw. Their arrivals do not advance blocks, and weights stay correct. |

## Compatibility and cost

- **Public API:** no change. New private `InternalSettings`:
  - `admission_ledger: bool`;
  - the rate gate (8 entries / 2 s);
  - `ledger_min_budget` (200 ms).
- **`SamplingStore`:** no change.
- **Storage:** one new object of about 200 bytes per pool, under the roster's prefix. Existing
  IAM grants for the roster cover it. On versioned buckets each arrival leaves
  a noncurrent version, as roster writes already do, so a noncurrent-version
  expiration rule is advisable for `v3/pools/`.
- **Request cost:** one extra GET (concurrent with the roster read) and one
  conditional PUT per process start, plus one GET and PUT on conflict.
- **Startup latency:** one additional conditional PUT on the decision path,
  always bounded by `startup_timeout`. Measure in-region before enabling by
  default (today's p99 is about 130 ms).
- **Trace metadata:** keys unchanged. `dial9.sampling.weight` carries `m`.
  Optionally add `dial9.sampling.admission = ledger | roster | creator |
  fallback` so production precision can be checked against the leader's
  profiler census. A new key is backward compatible because old traces leave
  it `undefined` in the JS decoder.

## Rejected alternatives

### Fill to `T + ε`

Under the same lock, admit iff fewer than `T + ε` profilers are live, and use
today's draw when arrivals exceed the rate gate. The headroom `ε` leaves
vacancies to fill when new processes start shortly before old ones stop.

The table below comes from the same kind of simulation, with `ε = ⌈√T⌉`. The
script is the second one in the [appendix](#appendix-simulation). The
"unpaired fallback" variant counts arrivals that find no vacancy. After
`2·N̂/T` such arrivals in a row, it takes today's draw for each further arrival.
Fast full surges are omitted because every rule falls back to today's draw and
matches today. `T = 10` follows the same pattern.

| T | Scenario | Rule | Profilers at end p5/p50/p95 | P(0 at end) | New-capacity share |
|---|---|---|---|---|---|
| 4 | in-place, slow | ledger block | 3/4/5 | 0.0% | – |
| 4 | in-place, slow | fill to T+2 | 6/6/6 | 0.0% | – |
| 4 | in-place, slow | fill to T+2, unpaired fallback | 6/6/6 | 0.0% | – |
| 4 | surge one at a time, slow | ledger block | 3/4/5 | 0.0% | – |
| 4 | surge one at a time, slow | fill to T+2 | 6/6/6 | 0.0% | – |
| 4 | surge one at a time, slow | fill to T+2, unpaired fallback | 6/6/6 | 0.0% | – |
| 4 | full surge, slow | ledger block | 3/4/5 | 0.0% | – |
| 4 | full surge, slow | fill to T+2 | 0/0/0 | 100.0% | – |
| 4 | full surge, slow | fill to T+2, unpaired fallback | 0/2/6 | 8.9% | – |
| 4 | scale-out 2x, slow | ledger block | 7/8/9 | 0.0% | 50% |
| 4 | scale-out 2x, slow | fill to T+2 | 6/6/6 | 0.0% | 0% |
| 4 | scale-out 2x, slow | fill to T+2, unpaired fallback | 6/9/12 | 0.0% | 28% |

What fill does better than the block rule:

- **The count does not depend on `N̂`.** In-place and one-at-a-time restarts
  end at exactly `T + ε` (6/6/6 at `T = 4`), against 3/4/5 for the block rule.
- **Profilers stay on the same hosts across in-place restarts.** This makes
  before/after comparisons like-for-like. The block rule picks new hosts every
  deployment. Neither is clearly better.

What it does worse:

- **Slow full surges end with zero profilers.** Old profilers stay live until
  the whole new fleet has started, so no arrival finds a vacancy. The arrivals
  are too slow to trip the rate gate. The unpaired fallback recovers part of
  this: 0/2/6 with 8.9% zero at `T = 4`, and 4/9/14 at `T = 10`.
- **Scale-out capacity gets no profilers.** The unpaired fallback gives it
  28–37% of profilers. The block rule gives it 50%, its share of the fleet.
- **It needs the exact live set.** The ledger must hold one slot per profiler.
  Each profiler releases its slot on clean exit, which is one extra write.
  Crashed or SIGKILLed holders are reaped from the profiler channel about two
  windows later. Until then, and for any vacancy left after a deployment's last
  arrival, the pool is short.
- **There is no design probability.** Admission depends on arrival order, so
  weights become ratio weights, `N̂ / live profilers`, refreshed every window,
  instead of `1/π`. This is unbiased only if profiled processes resemble the
  rest. Fallback-admitted processes, which carry `π`-based weights, would need
  the same ratio treatment.
- **The count sits at `T + ε`, not `T`.** Trims act only above `T + ⌈3√T⌉`.
  Reaching exactly `T` needs either `ε = 0`, which loses surge headroom, or a
  deterministic trim down to `T`.

Rejected: a slow full surge is a plausible deployment shape, and fill cannot
survive it without help from recorded exits.

### Fill paired with recorded exits

This variant removes fill's slow-surge failure. Every process records its
clean exit in the ledger with the same conditional write, and a profiler also
frees its slot. An arrival that finds an unmatched recorded exit replaces that
process, and it is admitted iff fewer than `T` profilers are live. An arrival
with no unmatched exit is adding capacity, so it uses the block rule. A slow
full surge therefore degrades to the block rule instead of to zero.

Results for `T = 4` follow. "Unclean exits" is the fraction of processes that
crash or are killed without recording their exit, with no slot cleanup during
the deployment. `T = 10` follows the same pattern. The script is the third one
in the [appendix](#appendix-simulation).

| T | Scenario | Unclean exits | Rule | Profilers at end p5/p50/p95 | P(0 at end) | New-capacity share |
|---|---|---|---|---|---|---|
| 4 | in-place | 0% | ledger block | 3/4/5 | 0.0% | – |
| 4 | in-place | 0% | paired fill + unpaired block | 4/4/4 | 0.0% | – |
| 4 | in-place | 10% | ledger block | 3/4/5 | 0.0% | – |
| 4 | in-place | 10% | paired fill + unpaired block | 2/3/4 | 0.1% | – |
| 4 | surge one at a time | 0% | ledger block | 3/4/5 | 0.0% | – |
| 4 | surge one at a time | 0% | paired fill + unpaired block | 4/4/4 | 0.0% | – |
| 4 | full surge, slow | 0% | ledger block | 3/4/5 | 0.0% | – |
| 4 | full surge, slow | 0% | paired fill + unpaired block | 3/4/5 | 0.0% | – |
| 4 | scale-out 2x | 0% | ledger block | 7/8/10 | 0.0% | 50% |
| 4 | scale-out 2x | 0% | paired fill + unpaired block | 7/8/9 | 0.0% | 50% |

The gain over the block rule is the last ±1, and only for in-place and
one-at-a-time restarts. Its costs:

- A conditional write on every process exit. In the observed pattern above,
  the exit is often recorded after its replacement has started, so a recorded
  exit must stay matchable for longer than the gap between batches: hours.
- An exact live-profiler set, with slots kept in the ledger.
- Leader cleanup of slots held by crashed or killed processes. A leaked slot
  makes the pool look full, so unclean exits push the result below the block
  rule (2/3/4 at 10%).
- Weight inheritance: a fill-admitted process has no design probability and
  must take the departing profiler's weight.

Rejected: the block rule gets most of the improvement and needs none of this.


### Mutex object with a lease

This needs two or three writes per arrival. A crashed holder blocks admissions
until its lease expires. The state still needs its own CAS. A CAS on the state
already is the lock.

### Ledger fields inside `roster.json`

Rejected because arrivals would extend the leader lease and contend with leader
passes. See [The micro lock is a conditional write on the state](#the-micro-lock-is-a-conditional-write-on-the-state).

### Systematic sampling with one random start

Admitting every `k`-th arrival is also near-exact, but it aliases with periodic
deployment orders. One random position per block costs at most ±1.

### A larger census budget

This is orthogonal. At `T = 4` the `N̂` error contributes about ±0.35 profilers.
The independent draw contributes ±2.

## Implementation plan

1. `protocol/admission.rs`:
   - ledger types, decode, and validation;
   - a pure `step(ledger, x, id, now) -> (Ledger, Decision)`;
   - `admit(...)`, which performs CAS, retry, and readback under a deadline.
2. `engine::prepare_using`:
   - read the roster and the ledger concurrently;
   - on the fresh-cutoff branch, call `admission::admit`;
   - use its decision when it returns one, with probability `1/m` and weight
     `m`;
   - otherwise keep today's draw.
3. `DecisionReason` and the startup `tracing` event: record the ledger outcome
   (selected, not selected, contended, rate limited, unavailable, budget).
4. `InternalSettings` knobs, off by default in the first implementation PR.
   Enable by default after S3 latency and contention measurements.
5. Update the README's "Implementation details".
6. Phase 2, a separate PR: trim deferral driven by ledger `arrivals`.

## Test plan

- **`step` unit tests (`rstest`):**
  - block creation, exhaustion, and early closure in both directions;
  - randomized rounding and `m = 1` when `N̂ ≤ T`;
  - `gap_ms` updates and the gate reopening after a quiet period;
  - `chosen` never influences closure.
- **Seeded statistical tests:**
  - per-position admission frequency ≈ `1/m` across seeds;
  - `n` sequential arrivals admit `n/E[m] ± 1`.
- **Engine tests** (paused time, `MemoryStore`):
  - sequential startups admit one process per block, with weight `m`;
  - a conflict leads to one retry and then today's draw;
  - `lose_write_acknowledgements` triggers a readback that recognizes the
    process's own revision, and a later commit by another arrival makes it
    fall back;
  - the rate gate and the low-budget skip both apply;
  - an unsettled roster never touches the ledger;
  - `operation_log` shows that arrivals never write `roster.json`.
- **Shuttle tests (`storage_shuttle_tests.rs`):** with concurrent arrivals,
  - committed positions are unique;
  - each block admits at most one process;
  - each process's decision matches its committed entry or today's draw.
- **S3 integration:**
  - `If-Match` 412 and 409 behavior;
  - startup latency with the extra PUT;
  - conflict rate at 1 and 5 arrivals per second.

## Open questions

1. **Gate threshold `K`.** The proposal is about 4/s, derived from an
   assumed 100 ms lock window. The observed workload peaked at 2 starts per
   second. Contention already degrades gracefully, so the gate mainly protects
   S3 during herd starts. Measure `d` before fixing the default.
2. **S3 409 `ConditionalRequestConflict`.** It currently maps to
   `WriteOutcomeUnknown` and is reconciled. If S3 guarantees no commit on 409,
   mapping it to `PreconditionFailed` saves a readback. The change would also
   affect roster writes.
3. **Phase 2 trim-deferral rule.** Is the `arrivals` delta over two windows
   the right signal?
4. **Bootstrap.** Once the ledger exists, should a new pool admit its first `T`
   arrivals (unknown weight, like the creator) instead of the creator plus
   `if_failed`?
5. **Default-on, or a public builder opt-in?** It adds a PUT to every startup,
   inside the existing timeout.

## Appendix: simulation

<details>
<summary>Python script that reproduces the table in "Expected precision"</summary>

```python
"""Compare startup admission rules across deployment patterns (N=200)."""
import math, random, statistics

def bernoulli(T):
    return lambda nhat, live: random.random() < min(1, T / nhat)

def ledger_block(T):
    s = {"m": 0, "pos": 0, "chosen": 0}
    def admit(nhat, live):
        if s["pos"] >= s["m"]:
            x = max(1.0, nhat / T); lo = math.floor(x)
            s["m"] = lo + (random.random() < x - lo)
            s["pos"], s["chosen"] = 0, random.randrange(s["m"])
        hit = s["pos"] == s["chosen"]; s["pos"] += 1
        return hit
    return admit

def fill_to_target(T):
    return lambda nhat, live: live < T

RULES = {"current (Bernoulli)": bernoulli, "ledger block": ledger_block,
         "fill-to-target": fill_to_target}

def trial(make, T, N, scenario):
    admit = make(T)
    nhat = lambda: N * (1 + random.gauss(0, 1 / math.sqrt(32 * T)))
    est = nhat()
    old = [False] * N
    for h in range(N):                      # previous deployment
        old[h] = admit(est, sum(old))
    before = {h for h in range(N) if old[h]}
    est = nhat()
    if scenario.startswith("in-place"):
        order = list(range(N)) if "same" in scenario else random.sample(range(N), N)
        low = sum(old)
        for h in order:                     # stop old process, start new one on the same host
            old[h] = False
            old[h] = admit(est, sum(old))
            low = min(low, sum(old))
        after = {h for h in range(N) if old[h]}
        return len(after), low, None, (len(before & after) / len(after)) if after else None
    new = []
    for _ in range(N):                      # start N new processes before any old one stops
        new.append(admit(est, sum(old) + sum(new)))
    if scenario.startswith("surge"):
        return sum(new), None, None, None   # then every old process stops
    total = sum(old) + sum(new)             # scale-out: old processes keep running
    return total, None, (sum(new) / total if total else 0), None

def q(xs, p): return sorted(xs)[int(p * (len(xs) - 1))]

random.seed(1)
N, TRIALS = 200, 4000
print("| T | Scenario | Rule | Profilers at end p5/p50/p95 | P(0 at end) | p5 low during | New-capacity share | Same hosts as before |")
print("|---|---|---|---|---|---|---|---|")
for T in (4, 10):
    for sc in ("in-place, same order", "in-place, random order", "surge (all new start, then old stop)", "scale-out 2x"):
        for name, make in RULES.items():
            r = [trial(make, T, N, sc) for _ in range(TRIALS)]
            end = [x[0] for x in r]; low = [x[1] for x in r if x[1] is not None]
            share = [x[2] for x in r if x[2] is not None]; same = [x[3] for x in r if x[3] is not None]
            print(f"| {T} | {sc} | {name} | {q(end,.05)}/{q(end,.5)}/{q(end,.95)} | {sum(e == 0 for e in end)/TRIALS:.1%} | {q(low,.05) if low else '–'} "
                  f"| {f'{statistics.mean(share):.0%}' if share else '–'} | {f'{statistics.mean(same):.0%}' if same else '–'} |")
```

</details>

<details>
<summary>Python script for the fill-to-T+ε comparison</summary>

```python
"""Fill to T+eps (fast bursts fall back to today's draw), with and without an unpaired-arrival fallback."""
import math, random, statistics

def draw(T, nhat): return random.random() < min(1, T / nhat)

def bernoulli(T, eps):
    return lambda nhat, live, fast: draw(T, nhat)

def ledger_block(T, eps):
    s = {"m": 0, "pos": 0, "chosen": 0}
    def admit(nhat, live, fast):
        if fast:
            return draw(T, nhat)
        if s["pos"] >= s["m"]:
            x = max(1.0, nhat / T); lo = math.floor(x)
            s["m"] = lo + (random.random() < x - lo)
            s["pos"], s["chosen"] = 0, random.randrange(s["m"])
        hit = s["pos"] == s["chosen"]; s["pos"] += 1
        return hit
    return admit

def fill(T, eps):
    return lambda nhat, live, fast: draw(T, nhat) if fast else live < T + eps

def fill_unpaired(T, eps, c=2.0):
    s = {"unpaired": 0}
    def admit(nhat, live, fast):
        if fast:
            return draw(T, nhat)
        if live < T + eps:
            s["unpaired"] = 0
            return True
        s["unpaired"] += 1      # many arrivals without a vacancy: arrivals outpace departures
        return s["unpaired"] > c * nhat / T and draw(T, nhat)
    return admit

def trial(make, T, eps, N, sc):
    admit = make(T, eps)
    nhat = lambda: N * (1 + random.gauss(0, 1 / math.sqrt(32 * T)))
    est = nhat(); old = [False] * N
    for _ in range(2):                          # two earlier slow in-place deployments reach steady state
        for h in random.sample(range(N), N):
            old[h] = False; old[h] = admit(est, sum(old), False)
    est = nhat()
    if sc == "in-place, slow":
        for h in random.sample(range(N), N):
            old[h] = False; old[h] = admit(est, sum(old), False)
        return sum(old), None
    if sc == "surge one at a time, slow":       # start one new, then stop one old
        new = []
        for h in random.sample(range(N), N):
            new.append(admit(est, sum(old) + sum(new), False)); old[h] = False
        return sum(new), None
    if sc.startswith("full surge"):             # every new process starts, then every old one stops
        fast = sc.endswith("fast"); new = []
        for _ in range(N):
            new.append(admit(est, sum(old) + sum(new), fast))
        return sum(new), None
    new = []                                    # scale-out 2x: old processes keep running
    for _ in range(N):
        new.append(admit(est, sum(old) + sum(new), False))
    total = sum(old) + sum(new)
    return total, (sum(new) / total if total else 0)

def q(xs, p): return sorted(xs)[int(p * (len(xs) - 1))]
random.seed(4)
N, TRIALS = 200, 3000
print("| T | Scenario | Rule | Profilers at end p5/p50/p95 | P(0 at end) | New-capacity share |")
print("|---|---|---|---|---|---|")
for T in (4, 10):
    eps = math.ceil(math.sqrt(T))
    rules = [("current (Bernoulli)", bernoulli), ("ledger block", ledger_block),
             (f"fill to T+{eps}", fill), (f"fill to T+{eps}, unpaired fallback", fill_unpaired)]
    for sc in ("in-place, slow", "surge one at a time, slow", "full surge, slow", "full surge, fast", "scale-out 2x, slow"):
        for name, make in rules:
            r = [trial(make, T, eps, N, sc) for _ in range(TRIALS)]
            end = [x[0] for x in r]; share = [x[1] for x in r if x[1] is not None]
            print(f"| {T} | {sc} | {name} | {q(end,.05)}/{q(end,.5)}/{q(end,.95)} | {sum(v == 0 for v in end)/TRIALS:.1%} "
                  f"| {f'{statistics.mean(share):.0%}' if share else '–'} |")
```

</details>

<details>
<summary>Python script for the fill-paired-with-recorded-exits comparison</summary>

```python
"""Record clean exits in the ledger. An arrival that pairs with a recorded exit uses fill-to-T;
an unpaired arrival (no recorded exit to replace) uses the ledger block rule."""
import math, random, statistics

class Block:
    def __init__(s, T): s.T, s.m, s.pos, s.chosen = T, 0, 0, 0
    def admit(s, nhat):
        if s.pos >= s.m:
            x = max(1.0, nhat / s.T); lo = math.floor(x)
            s.m = lo + (random.random() < x - lo); s.pos, s.chosen = 0, random.randrange(s.m)
        hit = s.pos == s.chosen; s.pos += 1
        return hit

class LedgerBlock:
    name = "ledger block"
    def __init__(s, T): s.b = Block(T)
    def exit(s, was_profiler, clean): pass
    def admit(s, nhat, slots): return s.b.admit(nhat)

class Paired:
    name = "paired fill + unpaired block"
    def __init__(s, T): s.T, s.b, s.pending = T, Block(T), 0
    def exit(s, was_profiler, clean):
        if clean: s.pending += 1
    def admit(s, nhat, slots):
        if s.pending > 0:                       # replaces a process that already left
            s.pending -= 1
            return slots < s.T
        return s.b.admit(nhat)                  # adds to the fleet (surge or scale-out)

def trial(cls, T, N, sc, unclean=0.0):
    rule = cls(T); est = N * (1 + random.gauss(0, 1 / math.sqrt(32 * T)))
    prof = {}; slot = set()                     # slot: profilers the ledger believes live
    def arrive(key):
        prof[key] = rule.admit(est, len(slot))
        if prof[key]: slot.add(key)
    def leave(key):
        clean = random.random() >= unclean
        if prof[key] and clean: slot.discard(key)   # unclean exits leak their slot (no reaping in-run)
        rule.exit(prof[key], clean); del prof[key]
    for h in range(N): arrive(("old", h))
    for h in random.sample(range(N), N):        # one earlier in-place deployment
        leave(("old", h)); arrive(("old", h))
    new = []
    if sc == "in-place":
        for h in random.sample(range(N), N): leave(("old", h)); arrive(("new", h))
    elif sc == "surge one at a time":
        for h in random.sample(range(N), N): arrive(("new", h)); leave(("old", h))
    elif sc == "full surge, slow":
        for h in range(N): arrive(("new", h))
        for h in range(N): leave(("old", h))
    elif sc == "scale-out 2x":
        for h in range(N): arrive(("new", h))
    live = sum(prof.values())
    share = sum(v for k, v in prof.items() if k[0] == "new") / live if sc == "scale-out 2x" and live else None
    return live, share

def q(xs, p): return sorted(xs)[int(p * (len(xs) - 1))]
random.seed(5)
N, TRIALS = 200, 3000
print("| T | Scenario | Unclean exits | Rule | Profilers at end p5/p50/p95 | P(0 at end) | New-capacity share |")
print("|---|---|---|---|---|---|---|")
for T in (4, 10):
    for sc, u in (("in-place", 0), ("in-place", 0.1), ("surge one at a time", 0), ("full surge, slow", 0), ("scale-out 2x", 0)):
        for cls in (LedgerBlock, Paired):
            r = [trial(cls, T, N, sc, u) for _ in range(TRIALS)]
            end = [x[0] for x in r]; share = [x[1] for x in r if x[1] is not None]
            print(f"| {T} | {sc} | {u:.0%} | {cls.name} | {q(end,.05)}/{q(end,.5)}/{q(end,.95)} | {sum(v == 0 for v in end)/TRIALS:.1%} "
                  f"| {f'{statistics.mean(share):.0%}' if share else '–'} |")
```

</details>
