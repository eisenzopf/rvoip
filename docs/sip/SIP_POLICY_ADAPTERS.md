# SIP policy application adapters

Enable the `sip-policy` feature on the rvoip SIP facade or the package that owns the integration. A custom receive loop can use the standalone policy crate with only SIP core types.

## Coverage

| Application surface | Installation | Facts supplied by the application | Decision coverage |
| --- | --- | --- | --- |
| Custom Rust SIP app | Compile a `PolicyEngine` and keep one `PolicySnapshot` for a request | Parsed SIP message, observed listener and peer, exact transaction match, independently verified principal, resolved destination, operation and grant | Ingress screening and route authorization. The application owns framing, admission, authorization side effects and telemetry. The current pack schema continues through the transaction stage. |
| Native transport or transport manager | Set one `IngressPolicy` for each receiving listener | Listener label and receiving path | Early screening for enabled UDP, TCP, TLS, WS and WSS paths that deliver parsed SIP. The transport supplies the observed peer. This hook covers ingress. |
| `Config`, `EndpointBuilder`, `StreamPeerBuilder`, `CallbackPeerBuilder`, `SessionBuilder` and app `SipConfig` | Set `with_sip_ingress_policy` before starting the listener | Listener label and ingress policy | Coordinator early screening on its supported UDP, TCP and TLS listeners. The builder hook supplies screening. These builders have no route check on automatic 3xx follow or native REFER and transfer-leg helpers. For application-handled targets, the application supplies the route check. |
| Bundled registrar and remote-endpoint registrar | Pass `SipRegistrationPolicy` when starting the registration server | Provisioned Digest realm/account binding, canonical AOR mapping and exact REGISTER grant | Native Digest stays authoritative for challenges and proof. The route hook runs before preparation and storage. For applications that use custom registration stores, call the policy before writing to that store. |
| Stateful proxy | Provide `ProxyRoutePolicy` in runtime options or install it before starting the event loop. Configure the optional early screen on the receiving transport. | A trusted transaction authorizer for protected peers, resolved operation and grants covering the next hop, concrete destination, selected transport and any transfer target | Published or protected inbound forwarding, relay, forwarded REGISTER, followed redirect and REFER authorization. Each concrete candidate is checked before transport preparation. The runtime preserves transaction-owned reply, ACK and CANCEL behavior. |
| `ProxyCoordinator` convenience constructors | Set route policy through runtime options before the coordinator starts | Trusted provisioning for route classification and exact candidates | The convenience transport setup supplies anonymous route context. Use a transaction manager with a trusted credential adapter when protected routes need verified identity. |

Install a pack containing `RequireRoutePermission` in Enforce mode to apply route denials. In Observe, the core decision exposes `would_action` and the adapter continues to its existing checks. The stack's transaction-aware `NewCallAdmission` and the standalone `RateLimiter` and `ConcurrencyLimiter` are separate capacity controls.

A custom receive loop can keep `ScreenedRequest.snapshot` through the same request's authorization. A native transport's early screen pins its ingress decision. The bundled registrar pins its route revision across proof and AOR lookup. The native proxy pins its route revision with the original verified identity through alternate candidates and reforks. Native ingress and the native route check acquire their snapshots at their respective stages.

Use `IngressPolicy::stats()` for fixed aggregate screening counts. A clone shares the same counters. The bundled registrar and proxy examples count resolver calls with application-owned counters. The existing authentication observer reports listener authentication outcomes. Attach an `AuthFailureObserver` to a native Digest listener or bundled registrar for per-rule failed-proof counts, tracked state counts and dropped observation counts. Custom verifier integrations can consume the returned alert once per failed transaction. [Authentication behavior catalog](../../crates/sip/sip-policy/AUTH_FAILURE_RULES.md)

[Bounded telemetry](SIP_POLICY_TELEMETRY.md) explains optional exports, scope isolation and native stage denominators.

[Original rule and control qualification](SIP_POLICY_ORIGINAL_RULE_QUALIFICATION.md) records the expected verdicts and measured side effects at these adapters.

## Run the examples

From the workspace root:

```sh
examples/15-sip-policy/run_demo.sh --debug
```

The examples workspace compiles separate binaries against public APIs and uses loopback sockets. The standalone example also runs with all application dependencies disabled. [Example commands and expected outcomes](../../examples/15-sip-policy/README.md)
