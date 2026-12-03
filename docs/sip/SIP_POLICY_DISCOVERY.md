# Offline SIP policy discovery

The `rvoip_sip_policy::discovery` module analyzes archived observations from
the version-one [telemetry API](SIP_POLICY_TELEMETRY.md). It detects repeated
activity across comparable windows within a listener and tenant, and emits
a typed hypothesis for later replay and review. Discovery runs in the
consumer's offline analysis process and consumes ordinary Rust data.

## Capture contract

Create a `DiscoveryPlan` with the timestamp and width of its first
half-open interval, the total number of intervals, the number of initial
reference intervals, and the expected exporter-local cohorts. A cohort
consists of the numeric listener label and, when configured, the tenant
pseudonym and its key epoch. Supply an entry for each planned interval that
has a usable capture. Omitted entries remain visible as missing evidence.

For each supplied interval, pass the cohort's cumulative `TelemetryStats`
before and after recording the interval and the corresponding dequeued
`TelemetryDetail` records. The collector must use the same exporter
generation, producer boundaries and cohort throughout the capture. Keep
coherent boundary snapshots and retain each enqueued detail once.
Telemetry counters are independent atomics and the wire schema lacks an
event ID. The collector owns conservation across export retries and needs
a capture manifest or equivalent durable offset tracking for that
guarantee. Start a new analysis when a restart or instrumentation change
breaks comparability. Keep epochs distinct.

Version, scope, time interval, counter monotonicity and coverage checks
reject inconsistent input. Adjacent windows must agree on the cumulative
counters at their shared boundary. Deliberate sampling and recorded delivery
loss remain visible as incomplete evidence. A collector must deliver
full-probability, fully reconciled detail to qualify a positive detection
window. An absent or insufficient interval breaks a run of matches. A
cohort needs complete reference periods, with real activity at the
authentication, transaction and authorization boundaries and zero
reference matches. Reference capture selection is owned by the operator.

The API bounds one analysis to 4,096 planned cohort/window pairs,
65,536 details per interval and 262,144 detail records total. Give larger
exports explicit, comparable replay segments. Downsampled segments still
report exact aggregate counts.

## Evidence and candidate review

| Signal | Meaning |
| --- | --- |
| Verified failure ratio | Verified failed proofs divided by successful plus failed proofs at the observed authentication boundary. Initial and stale challenges, unauthenticated traffic and pre-evaluation denials are excluded from the denominator. |
| New transactions | Exact count of authoritative new transaction classifications from the producer. The count includes all instrumented methods and excludes recorded retransmissions. |
| Destination diversity | Distinct protected provisioned destination pseudonyms in sampled authorization denies or Observe would-denies. Redacted or unclassified destinations remain an explicit limitation. |
| Concurrency | Largest in-flight value observed on a reservation event. An interval with no such detail has no observed peak. |
| Sample coverage | Exact offers, selection and queue outcome counts plus the count of details received. Behavior ratios use their own event denominator. |

Use `CandidatePredicate` to set the completed proof, verified failure
ratio, new transaction and destination diversity thresholds. Compile it
before using it to analyze a capture. Failure ratio comparisons use integer
parts per million. `DiscoveryReport` includes evidence for all periods and
cohorts so reviewers can see which legitimate recovery windows cleared or
met the thresholds. When a cohort has the configured number of adjacent
matching windows, `DiscoveryCandidate` carries the predicate, affected
cohorts and intervals, exact counts and limitations. The same typed
predicate can be replayed on independent complete windows.

A match indicates co-occurring behavior in a cohort. Authentication,
transaction, routing and concurrency observations may describe different
requests or sources. The proposal applies to the observed cohort and
windows. Routing authorization remains owned by the application. An
independent holdout and explicit governance precede adoption.
[Replay, approval and rollback](SIP_POLICY_CANDIDATE_ROLLOUT.md)

## Verification

The seeded public API fixtures use synthetic in-memory captures. They
cover repeated behavior, a legitimate recovery burst, distinct listener
and tenant scopes, sampling differences, dropped details, incomplete
intervals and deterministic replay. They assert the original generator's
counts and the candidate's quoted evidence.

| Capture | Observed result |
| --- | --- |
| Two contiguous known-pattern windows | Each contains 48 verified failures across 56 completed proofs, 80 new transactions, 64 deny or would-deny events across 96 route attempts, and 32 distinct protected destination tags. Each supplies all 304 details and has an observed concurrency peak of 24. Both contribute to one proposal. |
| Legitimate recovery window | 96 successful proofs, 96 new transactions, 96 granted routes, no failures or denials, and a peak of 48. The comparison retains the burst and reports no match. |
| Unequal sampling | The 1/2 recovery capture supplies 202 of 400 details and shows peak 46. The 1/32 pattern capture supplies 7 of 304 details and retains the exact aggregate counts. Incomplete detail prevents both from supplying a candidate match. |
| Missing or damaged capture | A gap, 301 full-queue drops, 304 disconnected-exporter drops, a lost accepted record, and an exporter counter reset each prevent a false repetition. |
| Cohort and schema controls | Tenant, listener and epoch stay isolated. An ineligible reference cohort cannot contribute a candidate. Unsupported predicate versions and invalid thresholds are rejected. |
| Repeatability | Reordering the same captured inputs produces identical serialized results. |

The integration target passed all eight tests on Rust 1.95.0 for
`aarch64-apple-darwin`. Both standalone feature runs passed 71 integration
tests and one doctest. They each retained one intentionally ignored
external verification test. The synthetic fixture at the recorded run had SHA-256
`ab5a9aeeba6e0ceada37d909a63dfe14afe26b11e86ed1b5dd28d646170118aa`.

```sh
cargo test --locked --offline -p rvoip-sip-policy --test discovery
cargo test --locked --offline -p rvoip-sip-policy --no-default-features
cargo test --locked --offline -p rvoip-sip-policy --all-features
cargo clippy --locked --offline -p rvoip-sip-policy --all-targets -- -D warnings
```
