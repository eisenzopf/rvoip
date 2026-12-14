# rvoip-sip-proxy

[![Crates.io](https://img.shields.io/crates/v/rvoip-sip-proxy.svg)](https://crates.io/crates/rvoip-sip-proxy)
[![Documentation](https://docs.rs/rvoip-sip-proxy/badge.svg)](https://docs.rs/rvoip-sip-proxy)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/eisenzopf/rvoip)

Transaction-stateful SIP proxy primitives for
[rvoip](https://github.com/eisenzopf/rvoip). Provides the
`StatefulProxy`, target-set processing, response-context aggregation,
and Via handling consumed by the
[`rvoip-sip`](https://crates.io/crates/rvoip-sip) umbrella API.

## Status

**Bounded RFC 3261 transaction-stateful proxy profile, updated by RFC 4320 and
RFC 6026.** The coordinated `0.5.10` release includes
transaction-stateful forwarding, parallel/sequential forking, Via and
Max-Forwards processing, response aggregation, CANCEL propagation, and
Timer C. The claim is limited to the behaviors and real-peer matrix named in
the conformance documents and becomes releasable only when the strict beta
gate passes.

The applicable normative behavior, known gaps, and executable evidence
required for a bounded claim are tracked in
[`docs/RFC3261_CONFORMANCE.md`](docs/RFC3261_CONFORMANCE.md). Baseline and
gate provenance are in
[`docs/CONFORMANCE_STATUS.md`](docs/CONFORMANCE_STATUS.md). A green unit
suite alone must not be represented as RFC conformance.

## Install

You usually don't depend on this directly — depend on
[`rvoip-sip`](https://crates.io/crates/rvoip-sip), whose
`api::proxy_coordinator::ProxyCoordinator` drives these primitives on top of
the shared dialog/transaction stack. If you want the raw transaction-layer
primitives:

```toml
[dependencies]
rvoip-sip-proxy = "0.5.10"
```

## Route authorization

Enable `sip-policy` and install a `ProxyRoutePolicy` on `StatefulProxy` before serving requests. Load a pack with `RequireRoutePermission` in Enforce mode to apply denials. The application resolver classifies each destination and supplies a grant for the transaction's verified principal. Published inbound routes can receive anonymous traffic. Protected inbound, relay, forwarded REGISTER, followed redirects and REFER targets require grants for the applicable operation.

The proxy checks a resolved SIP next hop before DNS and checks the concrete destination, transport and authority before preparing the downstream leg. Each followed redirect and alternate candidate goes through its own lookup. An active fork uses its pinned route-policy revision and original verified principal. Replies and transaction-owned acknowledgements use their existing routes. A matched end-to-end ACK is checked with its fork identity when available. The resolver receives anonymous context for a stateless request with no matching fork.

## License

Licensed under the MIT license. See the repository [LICENSE](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).
