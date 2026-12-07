# Near-exact startup admission for `dial9-sampling`

Status: proposed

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

The obvious rule to apply under the lock, "profile if fewer than `T` profilers
are live", is exact for stop-then-start restarts. It is rejected as the
default because it leaves zero profilers after surge deployments, never
profiles scale-out capacity, and profiles the same hosts forever
([Rejected alternatives](#rejected-alternatives)).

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
              └─ outcome unknown ──────► readback; own entry found? use it : today's draw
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
overwrite each other's blocks. Size is about 2 KB.

```json
{
  "revision": "01JF…",
  "arrivals": 1834,
  "block": { "salt": "01JF…", "length": 50, "position": 17, "chosen": 31 },
  "recent": [
    { "id": "01JF…", "at_ms": 1765000000000, "length": 50, "position": 16, "admitted": false }
  ]
}
```

- `revision`: a fresh ULID on every write, so a body-derived ETag cannot suffer
  ABA (same rule as the roster).
- `arrivals`: monotonic count of committed arrivals. Used for diagnostics and
  for phase 2 trim deferral.
- `block`: the open block. `length` is `m`. `position` is the number of
  committed arrivals in this block. `chosen ∈ [0, m)` is the position that
  will be admitted.
- `recent`: the last 16 committed arrivals. Used to reconcile uncertain writes
  and to enforce the rate gate.

### Admission rule

Let `x = max(1, N̂ / T)`, using the arriving process's own target and the
roster's fresh estimate.

```text
step(ledger, x, id, now):
  if ledger.block is absent
     or block.position == block.length                       # exhausted
     or block.length > 2·x or 2·block.length < x:            # stale size
      m      = floor(x) + Bernoulli(frac(x))                 # randomized rounding
      block  = { salt: ulid(), length: m, position: 0,
                 chosen: uniform[0, m) from hash(id, "admission-block", salt) }
  admitted = block.position == block.chosen
  weight   = block.length
  block.position += 1
  push_front(recent, { id, at_ms: now, length, position, admitted }); truncate(recent, 16)
  arrivals += 1; revision = ulid()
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
   readback GET within the budget. If `recent` contains this invocation's
   entry, use it. Otherwise use today's draw.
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
- **Explicit gate.** If the 8th entry in `recent` is less than 2 s old by the
  reader's clock (more than about 4 arrivals per second), skip the CAS and use
  today's draw. Gated processes do not write, so the attempted write rate stays
  near `K` even during a herd start. This protects the pool prefix from S3
  throttling that would also slow roster reads. Clock skew only makes this
  advisory gate more or less permissive. It never affects correctness.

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
| PUT outcome unknown | Readback through `recent`. If its entry is not found, today's draw. A committed but unseen admission can cost one profiler for that block. This is rare: it needs an uncertain write and no budget left for a readback. |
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
- **Storage:** one new 2 KB object per pool under the roster's prefix. Existing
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

### Fill to target: admit iff fewer than `T` profilers are live

This is the literal micro-lock rule. It is exact for stop-then-start restarts on
the same host. It is rejected as the default for these reasons:

- **Surge deployments end with zero profilers.** Examples are ECS
  `maximumPercent = 200` and Kubernetes `maxSurge`. New processes arrive while
  every old profiler is still live, so none is admitted. Then the old ones
  exit. Profiling cannot be enabled late, so the pool stays empty until the
  next deployment.
- **Scale-out capacity is never profiled.** The fleet profile then depends on
  old and new hosts behaving alike. Cold caches and traffic ramp-up on new
  capacity are exactly what that hides.
- **Sticky.** In an in-place restart, the host whose profiler just exited is
  the next arrival, so the same `T` hosts profile forever: 100% overlap in the
  table, versus 2–5%. Host effects such as hardware, noisy neighbors, and load
  balancer skew are never averaged out.
- **It needs an exact live set.** That requires slot release on clean exit,
  plus reaping crashed or SIGKILLed holders from the profiler channel, which
  lags by about two windows. A late vacancy at the end of a deployment stays
  unfilled.
- **Weights become ratio weights.** `N̂ / live` is an assumption about
  exchangeability, not a design probability.

Variants with headroom (admit while fewer than `T + H` are live, evict the
oldest) fix surge but steer profiling toward the newest processes and keep
restarting recorders.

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
  - `recent` truncation;
  - `chosen` never influences closure.
- **Seeded statistical tests:**
  - per-position admission frequency ≈ `1/m` across seeds;
  - `n` sequential arrivals admit `n/E[m] ± 1`.
- **Engine tests** (paused time, `MemoryStore`):
  - sequential startups admit one process per block, with weight `m`;
  - a conflict leads to one retry and then today's draw;
  - `lose_write_acknowledgements` triggers a readback that finds the
    process's own entry;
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

1. **Gate threshold `K`.** The proposal is about 4/s (8 arrivals within 2 s).
   Contention already degrades gracefully, so the gate mainly protects S3
   during herd starts. Is 1/s, as originally suggested, preferable?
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
