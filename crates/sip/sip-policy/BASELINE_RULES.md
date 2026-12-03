# Original baseline SIP policy rules

The crate ships two independent, opt-in profiles under its [MIT license](LICENSE). The default `PolicyEngine` remains disabled. Each constructor creates an engine with a caller-supplied revision and its own mode. Use the scanner engine at the receive adapter and the grant engine at the application authorization boundary.

## Scanner observation

Call `baseline::scanner_observation(revision, listener_id)` with the exact listener ID supplied by the receiving application. Each rule inspects a complete product name in decoded SIP request `User-Agent` values. Comparison is ASCII case-insensitive. An unversioned product and any syntactically valid product version qualify. Similar names, comments, other fields and missing or unparsed User-Agent values produce no product match.

The profile applies to `INVITE`, `REGISTER` and `OPTIONS` with one typed, untagged `To` header. Other listeners, other methods, responses, and possible in-dialog requests continue to native processing without a product classification. A request with a missing or ambiguous `To`, or one whose `To` has more than 32 parameters, is outside this profile. Native CRLF keepalives remain in transport framing. A SIP OPTIONS keepalive with an ordinary User-Agent continues as before. A To tag only excludes the request from this early product check. The transaction matcher still determines dialog membership.

| ID | Stage and listener | Predicate | Shipped action and default | Basis |
|---|---|---|---|---|
| `baseline-friendly-scanner` | Ingress on configured listener | Exact `friendly-scanner` product | `Discard` in Enforce. The profile starts in Observe and continues. | The SIPVicious author identifies this as a scanner User-Agent. [SIPVicious author report](https://blog.sipvicious.org/2010/11/distributed-sip-scanning-during/) |
| `baseline-pplsip` | Ingress on configured listener | Exact `pplsip` product | `Discard` in Enforce. The profile starts in Observe and continues. | The SIPPTS project documents this as a scanner User-Agent default. [SIPPTS project documentation](https://github.com/Pepelux/sippts/wiki/Command-scan) |
| `baseline-sipcli` | Ingress on configured listener | Exact `sipcli` product | `Continue` with a rule ID. The profile starts in Observe. | Kamailio names the identifier in its User-Agent examples. The vendor documents regular SIP calling and notification uses of SipCLI. [Kamailio User-Agent examples](https://github.com/kamailio/kamailio-wiki/blob/main/docs/tutorials/security/kamailio-security.md#secfilter-module), [KaplanSoft SipCLI](https://www.kaplansoft.com/sipcli/) |

SipCLI has lower priority than the two discard predicates, so one request with multiple products cannot use SipCLI to preempt a higher-priority match. The two scanner products share priority and use stable rule ID ordering. A product match records a client-supplied identifier. It grants no permissions. In Observe, a discard match returns effective `Continue` with `would_action` set to `Discard`. SipCLI returns effective and hypothetical `Continue` with its own rule ID. Custom observers can read that ID from the screening decision. The native ingress counters summarize evaluations, discards and would-discards. Switch modes through the engine only after reviewing the observed rule impact for that listener.

The identifiers and their field are factual references. The exact token grammar, method and listener scope, priority and actions are original rvoip rules. The profile uses no upstream rule text, configuration syntax or SIP message samples. [Pinned Kamailio field reference](https://github.com/kamailio/kamailio/blob/6a6a7027a46ca5128d9f925f4a98bbb44fb6ff4c/etc/kamailio.cfg#L668)

## Route permission

Call `baseline::route_permissions(revision)` and evaluate the engine with independently verified identity, the application's actual resolved route and any exact grant before the protected side effect. Treat `Continue` as a return to the application's remaining checks.

| ID | Stage and listener | Predicate | Shipped action and default | Basis |
|---|---|---|---|---|
| `baseline-exact-route-permission` | Authorization across supplied route lookups | Explicit public inbound route, or a complete verified principal and a matching grant for the exact tenant, destination, access class and operation | `Continue` for explicit public inbound or an exact permitted route. `Deny` for missing or mismatched facts. The profile starts in Enforce. | Original rvoip route permission and tenant-bound identity design. |

Use a distinct engine for the scanner profile so an ingress mode change cannot affect route authorization. Receiving an ingress classification, or continuing without one, supplies no route fact. Application adapters decide which concrete route operation a request would perform and evaluate the grant before forwarding, changing a registration, following a redirect or performing a transfer.

Run the catalog fixtures with `cargo test -p rvoip-sip-policy --test baseline_rules`.
