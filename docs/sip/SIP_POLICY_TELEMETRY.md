# Bounded SIP policy telemetry

Install a `TelemetrySink` where the application already knows the listener
and any tenant assigned to it. Keep its receiver on an exporter task.
The producer updates fixed-cardinality counters even when a sampled detail
cannot be queued. A full or disconnected detail queue leaves the SIP verdict
and the verifier's response in force.

```rust,ignore
use rvoip_sip_policy::telemetry::{SamplingRate, TelemetryConfig, TelemetrySink};

let sampling = SamplingRate::new(1, 100)?;
let (sink, receiver) = TelemetrySink::channel(TelemetryConfig::new(1024, sampling)?);
let listener = sink.scope(17)?;
// Use the configured listener handle at a trusted application boundary.
// Move the receiver to the export task and sample counters independently.
```

Use `IngressPolicy::with_telemetry(listener)` with rvoip's native transport
adapter. Use the portable scope's `record_ingress`, `record_transaction`,
`record_authentication`, `record_authorization` and `record_concurrency`
methods in custom adapters. Each call records one observation at its stated
boundary. Set the label and classification from trusted configuration,
the transaction matcher, the verifier or the route resolver as appropriate.

## Native boundaries

| Adapter | Exact count | Available detail |
| --- | --- | --- |
| Ingress on UDP, TCP, TLS, WS and WSS | Each decoded request screened before transport event delivery | Effective and hypothetical actions, typed method and transport, revision, and supported built-in rule ID |
| Tenant-bound listener authentication | Each completed configured evaluation, including competing evaluations before transaction publication | Initial and stale challenge, verifier-confirmed failure, authenticated, rejected, rate limited, or unavailable |
| Bundled registrar | Each native REGISTER authentication outcome and each route decision reached before mutation | Decoded transport, verifier classification, and exact route outcome. The authentication observation uses authoritative transport metadata. |
| Stateful proxy | Each candidate evaluation that reaches the configured route check, including applicable redirect and transfer candidates | Access class, operation, and the concrete candidate's transport when available. DNS and URI stages can have unknown transport. |

Native `NewCallAdmission::stats()` retains its own exact INVITE packet
and transaction counts, including its TLS admission hook. The portable
`record_transaction` takes an authoritative match result for custom
transaction producers. Use the corresponding stage denominator for each
ratio. Route observations derive `Public` or `Protected` from provisioned
facts, along with the typed operation. A candidate from another tenant
contributes a coarse result with its route metadata suppressed.
[Adapter boundaries](SIP_POLICY_ADAPTERS.md)

## Counting and privacy

The detail channel can buffer up to 16,384 records. One sink retains
up to 1,024 distinct configured listener and optional tenant cohorts.
Listeners carry a deployment-assigned numeric label. Applications may
share a receiver among cohorts of one trusted exporter or use separate
sinks. Each cohort retains its own exact cumulative counters. Read the
counters after a drained or quiescent interval for exact reconciliation.

```text
offered = not_sampled + sampled
sampled = enqueued + dropped_full + dropped_disconnected
```

`TelemetryStats::count` reports effective outcomes. `would_count` keeps
hypothetical actions separately. Aggregate counts and transaction match
counts continue when detail sampling is set to zero. Sampled records carry
their selection probability. Clock values are Unix milliseconds anchored
to one wall time and advanced by monotonic elapsed time. Tests inject a
fixed clock and sampling seed for reproducible selections.

The versioned detail record holds bounded numeric and enum values. It
omits custom rule labels, extension method text, raw peers, credentials,
SIP headers, bodies, SDP and phone numbers. A known built-in rule may be
represented by its typed rule ID.

To opt into source and destination correlation, configure the sink with
an internally managed secret and increasing epoch through
`TelemetryConfig::with_key`, then register an explicitly provisioned
tenant through `TelemetrySink::tenant_scope`. Identifiers are scoped HMAC
pseudonyms. A listener-only scope publishes no identity pseudonyms.
Use `rotate_key` on the coordinator task. Queued records keep their
recorded epoch and new observations use the new epoch. Cohort counters
remain cumulative across rotation. Retain key epochs and observation
windows according to the application's authorized retention policy.

## Saturated exporter verification

The local benchmark supports `--saturated-telemetry` on the existing
SIP policy baseline runner. The feature enables one detail queue slot and
selects every detail. The receiver stays open and undrained throughout each
call workload. The runner requires one enqueued record per process, a full
queue for every subsequent sample, exact counts and a successful offered
call schedule. It reports the same throughput, latency, CPU, RSS and
dispatch diagnostics used for the frozen baseline. Use the system
allocator instrumentation for the separate allocation comparison.
[Baseline and budgets](SIP_POLICY_ACCEPTANCE_BASELINE.md)

The 900-call UDP workload passed one warmup and five measured runs in
each profile. Each process enqueued one detail and reported every
subsequent selection as a full-queue drop. Across the 12 runs there were
zero SIP errors and zero transaction dispatch backpressure samples.
The preliminary profile check detected an omitted compile-time feature
label. The final runs use the corrected feature reporter and identical
workload settings. [Versioned performance evidence](sip-policy-telemetry-perf-6.1.json)

| UDP metric | Measured median | Frozen limit |
| --- | --- | --- |
| Completed calls per active second | 89.99 | ≥ 85.50 |
| Setup p50 | 2.016 ms | ≤ 2.178 ms |
| Setup p99 | 4.090 ms | ≤ 4.822 ms |
| Average CPU | 35.53% | ≤ 41.68% |
| Process peak RSS | 305.02 MiB | ≤ 334.81 MiB |
| Transaction dispatch depth | 1 | ≤ 3 |
| System allocator calls per completed cycle | 5,974.18 | ≤ 6,274.26 |

The portable suite passed 63 integration tests and one doctest. Fifteen
native listener, ingress and registrar tests, seven transport tests and
six proxy route tests passed. The native pressure fixture completed two TCP
calls and preserved three silent ingress discards. It reconciled nine
offers as one enqueued detail, four full-queue drops and four disconnected
drops. None of the eight synthetic canaries appeared in captured INFO
logs, JSON records or Debug output.
