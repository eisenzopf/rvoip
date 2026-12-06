# Original SIP policy rule qualification

Item 5.4 qualifies the original rvoip rules and the native controls used
alongside them. The tests compare the decision with work actually performed
at the next stage. The crate inventory labels the four original pack rules
and the two MIT CrowdSec adaptations individually. Native validity and
admission controls retain their own stage-specific contracts.
[Shipped rule inventory](../../crates/sip/sip-policy/RULE_PROVENANCE.json) ·
[Baseline catalog](../../crates/sip/sip-policy/BASELINE_RULES.md)

## Functional references

| Covered behavior | Reference and original implementation |
| --- | --- |
| Required request headers and CSeq method consistency | Kamailio's sanity module informed the validation coverage. rvoip checks typed fields in `sip-core` and applies them at its receive and transaction stages. It drops requests whose response-routing fields are missing and returns 400 for the tested answerable OPTIONS with a mismatched CSeq method. [Pinned Kamailio sanity source](https://github.com/kamailio/kamailio/blob/6a6a7027a46ca5128d9f925f4a98bbb44fb6ff4c/src/modules/sanity/sanity.c#L339) · [rvoip validation](../../crates/sip/sip-core/src/validation/inbound.rs) |
| Forwarding hop budget | The proxy enforces the RFC forwarding limit. INVITE at zero hops yields 483 before route resolution or branch creation. OPTIONS addressed to a local endpoint can be answered at zero hops. The bundled proxy enables hop enforcement by default. Legal compact field names are decoded before validity and routing checks. [RFC 3261 forwarding checks](https://www.rfc-editor.org/rfc/rfc3261.html#section-16.3) · [Pinned Kamailio routing example](https://github.com/kamailio/kamailio/blob/6a6a7027a46ca5128d9f925f4a98bbb44fb6ff4c/etc/kamailio.cfg#L699) · [rvoip proxy](../../crates/sip/sip-proxy/src/proxy.rs) |
| Scanner product tokens | Kamailio's User-Agent check identifies the field. The decoded product grammar, ASCII case handling, listener and initial-method scope, decisions and fixtures are rvoip's. [Pinned Kamailio secfilter source](https://github.com/kamailio/kamailio/blob/6a6a7027a46ca5128d9f925f4a98bbb44fb6ff4c/src/modules/secfilter/secfilter.c#L100) · [Baseline catalog](../../crates/sip/sip-policy/BASELINE_RULES.md) |
| Independent budgets and destination classes | OpenSIPS informed the choice to measure source packet pressure, named rate budgets, concurrency and destination mix independently. rvoip uses its transaction admission gate and exact verified-principal permits. The fixture labels destinations using provisioned application route facts. [Pinned OpenSIPS pike](https://github.com/OpenSIPS/opensips/blob/a952bbbebaa7ea4c000a63bfb3527974d32e0625/modules/pike/pike.c#L82) · [Ratelimit](https://github.com/OpenSIPS/opensips/blob/a952bbbebaa7ea4c000a63bfb3527974d32e0625/modules/ratelimit/ratelimit.c#L130) · [Fraud detection](https://github.com/OpenSIPS/opensips/blob/a952bbbebaa7ea4c000a63bfb3527974d32e0625/modules/fraud_detection/fraud_detection.c#L265) |
| Authentication categories | The Fail2ban Asterisk and FreeSWITCH filters informed the failure categories. rvoip derives categories from the completed verifier outcome and the application separates failed proof, ordinary initial challenge and route denial. [Pinned Fail2ban Asterisk filter](https://github.com/fail2ban/fail2ban/blob/e1ae1b580c17645c8434acca8663e6c0bca95fa2/config/filter.d/asterisk.conf#L23) · [FreeSWITCH filter](https://github.com/fail2ban/fail2ban/blob/e1ae1b580c17645c8434acca8663e6c0bca95fa2/config/filter.d/freeswitch.conf#L27) · [rvoip outcome catalog](../../crates/sip/sip-policy/AUTH_FAILURE_RULES.md) |
| Route permissions | rvoip authorizes the application's exact resolved destination, tenant, operation and verified principal before protected forwarding or storage. [Policy adapters](SIP_POLICY_ADAPTERS.md) |

The Kamailio and OpenSIPS C sources were inspected under GPL-2.0-or-later.
The Fail2ban repository's GPLv2 text applies to the inspected filters.
These sources guided coverage and the choice of signals. The original
rvoip code and fixtures independently express those requirements. The
CrowdSec adaptations have separate pins and an accompanying MIT notice.
[CrowdSec qualification](provenance/crowdsec/README.md)

## Protocol and scanner side effects

| Control | Expected verdict and measured next stage | Fixture |
| --- | --- | --- |
| Missing routing fields | Individually omitting Via, From, To, Call-ID or CSeq produces silence, zero live or compact transactions, and zero route lookups or backend datagrams. | [Live proxy protocol checks](../../crates/sip/sip-proxy/tests/proxy_real_transports.rs) |
| Request and CSeq method mismatch | The proxy sends a correlated 400 and performs zero route lookups or backend sends. | [Live proxy protocol checks](../../crates/sip/sip-proxy/tests/proxy_real_transports.rs) |
| Forwarding hop limit | A zero-hop INVITE receives correlated 483 with zero client transactions, retained branch slots or backend sends. A compact OPTIONS enters the proxy with one remaining hop and reaches the backend with zero. The backend's 200 reaches the client after one route lookup. | [Live proxy protocol checks](../../crates/sip/sip-proxy/tests/proxy_real_transports.rs) · [Hop-limit regressions](../../crates/sip/sip-proxy/tests/stateful_proxy_single_target.rs) |
| `baseline-friendly-scanner` | Exact, versioned and mixed-case products report the rule ID. Observe delivers the request, Enforce suppresses its UDP event and response. Similar products continue. | [Product variants](../../crates/sip/sip-policy/tests/baseline_rules.rs) · [UDP transport counters](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) |
| `baseline-pplsip` | Exact, versioned and mixed-case products report the rule ID. Observe delivers the request, Enforce suppresses its UDP event and response. Similar products continue. | [Product variants](../../crates/sip/sip-policy/tests/baseline_rules.rs) · [UDP transport counters](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) |
| `baseline-sipcli` | Exact, versioned and mixed-case products report the rule ID. Both modes deliver the request. Similar products continue. | [Product variants](../../crates/sip/sip-policy/tests/baseline_rules.rs) · [UDP transport counters](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) |
| Ordinary SIP client traffic | Missing User-Agent, prefixed/suffixed product near-misses and ordinary untagged OPTIONS continue. The packaged UDP scenario completes seven evaluations with two enforce discards, two observe-only would-discards and five delivered requests with responses. | [Product variants](../../crates/sip/sip-policy/tests/baseline_rules.rs) · [UDP transport counters](../../crates/sip/sip-transport/tests/ingress_policy_loopback.rs) |

## Admission, identity and side effects

| Control | Expected outcome and measured effect | Fixture |
| --- | --- | --- |
| Native parsed INVITE arrivals and distinct transactions | Three arrivals of one UDP request produce three packet observations, one new transaction, one gate decision, one server transaction and one application event. Both retransmissions reuse the 180 response. A separately identified INVITE adds one to each native admission count. The ingress-discarded control contributes zero to the call gate. | [UDP packet and transaction accounting](../../crates/sip/rvoip-sip/tests/new_call_admission.rs) |
| Native admission recovery | With the gate closed, a new INVITE receives a 503 and the existing CANCEL and BYE complete. Reopening lets two calls complete setup and teardown. Both peers drain. The final totals are four accepted new transactions, five decisions and one rejection. | [Overload and call recovery](../../crates/sip/rvoip-sip/tests/new_call_admission.rs) |
| Custom packet rate budgets | The application calls `RateLimiter::check_source` with the observed source IP. The per-source and aggregate buckets charge allowed admissions. Mapped IPv4 and an alternate source port share the same source key. A full key table falls back to the remaining aggregate budget. | [Rate and capacity fixtures](../../crates/sip/sip-policy/tests/local_limits.rs) |
| Per-trunk and node capacity | Twelve racing attempts across six trunks acquire three permits under a node cap of three and a per-trunk cap of one. Each successful caller belongs to a different verified trunk. Teardown returns all permits. | [Concurrent reservations](../../crates/sip/sip-policy/tests/local_limits.rs) |
| Equal-volume recovery and destination shift | Both eight-attempt waves fit separate source and verified-principal rates. The first wave offers six public and two protected destinations and forwards all eight. The second offers two public and six protected destinations and forwards four. The four requests that lack exact grants create zero forwarded operations. The fixture classifies both waves from provisioned route facts before evaluating their grants. | [Destination-class replay](../../crates/sip/sip-policy/tests/local_limits.rs) |
| Verified identity with a changed address | The same valid Digest credential reaches the application as the same provisioned principal from IPv4 and IPv6. A valid credential belonging to another tenant receives 403 and produces zero admitted calls on the local tenant. | [Listener tenant binding](../../crates/sip/rvoip-sip/tests/adapter_listener_tenant_binding.rs) |
| Protected REGISTER | A valid foreign proof receives 403 for both replacement and removal while a same-AOR mutation lease is held. It produces zero writes. A valid local proof creates one allowed registration binding. | [Registrar authorization and mutation](../../crates/sip/rvoip-sip/tests/route_policy_registration.rs) |
| Redirect, relay and transfer | An exact grant allows its original destination. Forbidden redirect, relay candidates and REFER targets produce zero unauthorized branches. A separately granted redirect creates one new branch to its exact destination. | [Proxy permission spies](../../crates/sip/sip-proxy/tests/proxy_route_policy.rs) |

Native `NewCallAdmission` counts parsed INVITE arrivals and matched
transaction work through separate counters. Deploy a standalone source
budget at the adapter's receive boundary to charge each eligible packet.
The native listener's authentication budget applies at the authentication stage.

The destination-class replay uses the application's supplied classifications
and test-owned aggregate counts. The runtime evidence for bounded exports
and offline pattern identification is tracked in items 6.1 and 7.1.

## Verification

The locked offline runs passed 56 standalone integrations and one doctest,
20 native SIP tests, seven ingress transport tests and 37 proxy tests.
The recovery fixture passed three additional loopback runs. The six-entry
provenance inventory, workspace formatting and strict standalone Clippy
also passed.
