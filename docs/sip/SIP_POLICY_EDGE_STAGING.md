# Edge staging with the public SIP policy API

The external `sip-policy-examples` package builds an Edge reference
service against the rvoip workspace. It uses public UDP transport,
transaction, Digest authentication, proxy, and SIP policy interfaces.
The staging results below were recorded on rvoip 0.5.2. The staging test starts
two independent nodes with their own transaction managers, scanner
engines, Digest configurations and telemetry queues. Both nodes run in a
single test process and use explicitly provisioned loopback addresses.

## Service configuration

Each node has an anonymous inbound socket and an authenticated trunk
socket. The application provisions the published URI, protected relay URI,
their exact UDP next hops, and one tenant-bound trunk grant. Native
Digest proof and provisioning bind the trunk principal when a request
arrives from a new address. The scanner engine has its own revision and
mode. The independent route permission engine remains in Enforce
throughout scanner reload, mode changes, and rollback.

The example exports bounded redacted details and exact aggregate
snapshots. Fleet comparison belongs to the application, which labels
per-node and per-listener observations and stores their revisions beside
the wire and backend outcomes. Credential distribution, tenant
provisioning and storage also remain with the service. This stage uses
local service configuration and a synthetic backend.

Run the wire test from the rvoip workspace root.

```sh
cargo test --locked --offline --manifest-path examples/Cargo.toml \
  -p sip-policy-examples --test demos --test edge_staging
```

The optional single-node executable takes the public bind, trunk bind,
public backend, and protected backend socket addresses, in that order.
Set the test credential through `RVOIP_EDGE_TRUNK_USER` and
`RVOIP_EDGE_TRUNK_PASSWORD`. It starts the same service used by both
local staging nodes and stops on Ctrl-C.
[External example source](../../examples/15-sip-policy/src/edge.rs)

## Wire results

Both nodes received equivalent baseline traffic. Anonymous published
OPTIONS forwarded and returned 200. Anonymous protected OPTIONS returned
403. Every valid Digest-bound trunk request forwarded and received 200,
and an invalid proof returned 401. Neither negative case appeared at a
backend. On Darwin, the same local node accepted the same provisioned
trunk credentials with a challenge at `::1` and valid proof arriving
from `fe80::1%lo0`. The fixture checks the IP and port actually observed
by the SIP listener.

| Phase | Node A | Node B | Published arrivals A/B |
| --- | --- | --- | --- |
| Matched passive population | Revision 1 Observe | Revision 1 Observe | 3/3 |
| Reload one node | Revision 2 Enforce, replacement product silent | Revision 1 Observe | 2/3 |
| Roll back pack while enforcing | Revision 1 Enforce, original product silent | Revision 1 Observe | 2/3 |
| Restore approved mode | Revision 1 Observe | Revision 1 Observe | 3/3 |

Both independent permission engines remained at revision 1 in Enforce.
Each node admitted five authenticated protected OPTIONS. Each recorded
six initial challenges, five bound proofs and one invalid proof. Node A
and B reported 30 and 32 public observations and 29 trunk observations
each. The fixture reconciles those aggregate counts against revision-
tagged details and exact backend arrivals. The four prior demos and
the new two-node fixture passed together on Rust 1.95.0.

Wire fixture SHA-256 at the recorded run `aec8767a60d9b3f0bb33e2d51ea54dfc07dda476d5d21a210728ae103c6ad2c9`.
Aggregate example log SHA-256 `1e46fa3e8945ca50476d92396b609e143614f6ab19a5919309c2493af7b36414`.

## Release workload

The local processor, toolchain, and budgets match item 1.2. The two Edge
nodes, a staged SIP caller and the synthetic backend share one process.
The offered rate follows the frozen envelope of 900 calls, a two-second
triangular ramp to 100 peak calls per second, eight steady seconds and
two seconds of cooldown. Calls alternate between the two published UDP
lanes and complete INVITE, 200, ACK, BYE and 200. The load uses a SIP SDP
offer and answer. The independent wire capture exercises the Digest
trunk and actual authorized and unauthorized decisions.

The Edge topology qualifies its own public signaling cohort under the
[frozen UDP limits](SIP_POLICY_ACCEPTANCE_BASELINE.md). The integrated
Endpoint and verified-TLS regression profiles remain recorded separately
in the [library qualification](SIP_POLICY_RELEASE_QUALIFICATION.md).
Stage setup timing starts before building and sending the INVITE and
ends at its first matching final 200. Process CPU uses the exact change
in user and system CPU time across load and drain. OS peak RSS covers
the entire process. Counted System runs measure Rust allocations and
reallocations during load and drain. Both load profiles include native
transaction queue timing and the staged scanner revision skew.

The two release allocator profiles each completed one warmup and five
measured trials. Every run completed all 900 calls, 450 on each node,
with zero dispatch backpressure and zero UDP worker drops. Each node's
one-entry detail queue stayed full after its first record and tracked
the remaining drops. Node A ran scanner revision 2 in Enforce and node B
ran revision 1 in Observe. Both enforced route permissions at revision 1.

| Metric | Edge median | Frozen UDP limit |
| --- | ---: | ---: |
| Completed calls per active second | 89.99 | ≥ 85.50 |
| Setup p50 (ms) | 1.144 | ≤ 2.178 |
| Setup p99 (ms) | 2.344 | ≤ 4.822 |
| Process CPU (%) | 24.96 | ≤ 41.68 |
| Process peak RSS (MiB) | 109.64 | ≤ 334.81 |
| Sampled dispatch queue depth | 0 | ≤ 3 |
| Rust allocations per call cycle | 4,223.89 | ≤ 6,274.26 |

Each metric passed its unrounded limit. The System profile also passed
the queue depth gate. The public example demos and the two-node wire
test passed in both debug and release configurations.

[Per-run release evidence](sip-policy-edge-staging-perf-8.1.json)

To reproduce the measurements, build `policy-edge-load` in release mode
with `edge-load` and preserve that executable. Rebuild with
`edge-system-allocator` and preserve the second executable. Run
[`sip_policy_edge_staging.py`](../../scripts/bench/sip_policy_edge_staging.py)
with both executables, both exact build commands, and an empty output
path. The archived receipt records the build commands and feature modes.
