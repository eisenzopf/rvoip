# Integrated SIP policy qualification

Item 6.2 qualifies the rvoip 0.5.2 SIP policy library, its opt-in adapters
and the benchmark workloads used to establish its local release budgets.
The matrix records the mechanism and the receiving boundary exercised by
each fixture. Each adapter applies its own supported policy operation.
[Adapter API and scope matrix](SIP_POLICY_ADAPTERS.md) ·
[Frozen acceptance and performance baseline](SIP_POLICY_ACCEPTANCE_BASELINE.md)

## Standalone and adapter matrix

| Surface | Qualified behavior | Evidence |
| --- | --- | --- |
| Standalone evaluator | Disabled, Observe and Enforce, including listener and method controls, bounds, deterministic compiled pack decisions, invalid reload, rollback, and pinning one revision through a custom request's later stages | [Policy types and fixture targets](../../crates/sip/sip-policy/tests) |
| Native decoded ingress on UDP, TCP and verified TLS | Allow delivery and response, effective silent discard, and Observe-mode would-discard counters before transaction delivery | [Five-transport ingress fixtures](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) · [Native early policy fixtures](../../crates/sip/rvoip-sip/tests/early_policy_screening.rs) |
| WS and WSS transport ingress | Decoded SIP screening, flow-correlated delivery and test-owned SIP responses | [Five-transport ingress fixtures](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) |
| Listener Digest and TLS identity | UDP Digest challenge, verified proof, tenant alignment and denial, and same trunk identity after source address change. Separate verified TLS and WSS certificate fixtures establish peer binding. | [Listener identity fixtures](../../crates/sip/rvoip-sip/tests/adapter_listener_tenant_binding.rs) · [TLS and WSS peer identity fixtures](../../crates/sip/sip-transport/tests/mtls_server_auth.rs) |
| Public Endpoint, CallbackPeer and StreamPeer ingress | Endpoint fixtures cover the configured receive adapter. Public CallbackPeerBuilder and StreamPeerBuilder installs each yield one silent UDP discard and one delivered control answered by its application with 486. | [Native policy and public builder fixtures](../../crates/sip/rvoip-sip/tests/early_policy_screening.rs) |
| Managed INVITE transactions | UDP retransmits replay the same response without a second transaction decision. TLS reader and dispatch compose without double charging. Established controls and recovery calls complete after shedding. | [Native call admission](../../crates/sip/rvoip-sip/tests/new_call_admission.rs) · [TLS policy admission](../../crates/sip/rvoip-sip/tests/new_call_admission_tls_policy.rs) |
| UDP bundled registrar | Initial challenge, exact protected authorization before prepare or write, no mutation on denied updates or removals, and a positive stored binding | [Registrar route fixtures](../../crates/sip/rvoip-sip/tests/route_policy_registration.rs) |
| Stateful proxy | Real UDP, TCP and verified TLS signaling and teardown. Protected redirect, relay and transfer verdicts exercise UDP destination, DNS and branch spies. TCP and verified TLS also return 403 on the incoming flow for an ungranted protected candidate, with zero downstream connects or client transactions. | [Real transport fixtures](../../crates/sip/sip-proxy/tests/proxy_real_transports.rs) · [Proxy permission fixtures](../../crates/sip/sip-proxy/tests/proxy_route_policy.rs) |
| Custom consumer | External standalone, endpoint, registrar and proxy examples install the same revision using public APIs | [Example commands and outputs](../../examples/15-sip-policy/README.md) |

The WS/WSS cells describe the verified transport boundary. High-level
WS/WSS calls, browser interoperability, outbound WSS and protected route
operations over those transports require their own qualification.
The native endpoint ingress hook and the application-owned route
authorization adapters have distinct contracts. A standalone custom
consumer can use one pinned snapshot at all of its request stages. Native
screening and native route authorization each pin the revision at their
own boundary. The stateful proxy retains its pinned authorization across
routing candidates and reforks.

The candidate discovery and governed promotion matrix is tracked in items
7.1 and 7.2. Production deployments control admission conditions and
capacity separately from this release qualification.

## Functional run receipt

Both standalone feature variants passed 63 integrations and one doctest.
The default transport profile passed 222 tests and the reduced
plain-WS profile passed seven. The visible integration suites passed
36 native facade and adapter tests and 60 real and simulated proxy tests.
The default facade and opt-in policy facade checked successfully. The four
public API binaries ran in the examples workspace, including the standalone
binary with its application dependencies disabled. The core and policy
Cargo archives built successfully, and the policy archive validated all
six provenance entries.
[Functional command and log receipt](sip-policy-functional-6.2.json)

## Lifecycle, failure and reuse

The native TCP pressure fixture completed a real call and teardown with a
full detail queue, then another call and teardown after disconnecting the
receiver. The independent UDP proxy lifecycle fixture held one authorized
INVITE at a route boundary during seven valid and invalid reload pairs.
Its URI and socket evaluations stayed at revision 1. A subsequent request
used revision 8. Rollback restored revision 7 and the denied destination
produced zero unauthorized downstream requests. The fixture uses a
trusted synthetic transaction-authorizer principal. Native Digest proof
has its own wire suite.

The proxy fixture also exercises a bounded table with 64 synthetic source
identifiers and a four-key maximum. The application-owned call permit
releases at teardown, expired limiter keys drain at their one-second
clock boundary, and the transaction manager reaches zero retained
transactions at shutdown. A fresh instance rebinds the same UDP address.
Proxy response-context and branch-slot expiry are verified separately by
the paused-time retention fixture, including its final zero counts.
[Proxy lifecycle and permissions](../../crates/sip/sip-proxy/tests/proxy_route_policy.rs) ·
[Proxy capacity and expiry](../../crates/sip/sip-proxy/tests/stateful_proxy_single_target.rs)

## Release-mode performance

The eight profiles use the item 1.2 host, toolchain, dispatch settings
and offered schedule. Each profile has one warmup and five measured runs.
Every run offered and completed 900 loopback calls at 100 peak CPS.
The benchmarks recorded zero semantic errors and zero transaction
dispatch drops. The independent wire fixtures recorded zero unauthorized
forwards. The qualification uses a generated test CA for verified TLS.

The installed profiles attach the bundled Observe pack to ingress
without a detail sink or background policy changes. The stressed profiles
start with the same pack, then reload successive valid Observe packs
while a capacity-one detail queue remains full. A separate bounded rate
table on the test worker supplies source churn using synthetic metadata
and caps retained keys at 64. The independent lifecycle and wire fixtures
exercise exporter disconnect, graceful shutdown and restart. The runner
checks effective workload settings and actual policy counters before a
point is accepted. Preliminary workload checks are excluded from medians.

| Metric | UDP installed | UDP stressed | UDP limit | TLS installed | TLS stressed | TLS limit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Completed calls per active second | 90.00 | 89.99 | ≥ 85.50 | 89.99 | 89.99 | ≥ 85.49 |
| Setup p50 (ms) | 1.995 | 2.002 | ≤ 2.178 | 2.076 | 2.092 | ≤ 2.271 |
| Setup p99 (ms) | 3.944 | 3.867 | ≤ 4.822 | 3.928 | 3.938 | ≤ 4.888 |
| Process CPU (%) | 34.51 | 34.54 | ≤ 41.68 | 44.99 | 46.56 | ≤ 55.26 |
| OS peak RSS (MiB) | 305.34 | 305.56 | ≤ 334.81 | 200.34 | 200.53 | ≤ 220.28 |
| Sampled transaction dispatch depth | 1 | 1 | ≤ 3 | 1 | 1 | ≤ 3 |
| Rust allocations per cycle | 5,976.63 | 5,978.90 | ≤ 6,274.26 | 7,385.41 | 7,389.36 | ≤ 7,757.46 |

Timing, CPU and OS peak RSS use mimalloc. The System allocator profiles
count Rust allocation and reallocation calls. The table rounds values
for display. Each gate uses the unrounded item 1.2 formulas. Sampled
queue depth remained below capacity in all runs. Every stressed run
reconciled detailed offers with one queued event and all remaining
events counted as full-queue drops, while the associated policy
decisions and admitted calls completed.

[Per-run performance evidence](sip-policy-release-perf-6.2.json)

To reproduce, build the two item 1.2 binaries with the same settings
and add `sip-policy` to the Cargo feature list. Pass `--installed-policy`
to the benchmark runner for the first four profiles and
`--qualification-stress` for the repeats. Use `--diagnostics` with
mimalloc or add `perf-system-allocator` and use `--allocation-diagnostics`
to count allocations. The receipt includes exact build commands,
runtime settings, binary and source digests, and per-run report hashes.
