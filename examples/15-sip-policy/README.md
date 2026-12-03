# SIP policy examples

Run the four loopback examples from the repository root.

```sh
examples/15-sip-policy/run_demo.sh --debug
```

The script uses the release build by default. To build and run just the transport-independent example, use `--standalone-only` or run Cargo directly.

```sh
cargo run --locked --manifest-path examples/Cargo.toml -p sip-policy-examples \
  --no-default-features --bin policy-standalone
```

All four consumers load [the same JSON pack](policy-pack.json). It silently discards one exact User-Agent product on the example listener and evaluates grants for protected operations. The remaining SIP messages and credentials are local fixtures.

| Example | What it demonstrates |
| --- | --- |
| [Standalone](src/bin/policy-standalone.rs) | A borrowed SIP request and one pinned revision. The fixture supplies the result of a successful application verifier and compares a granted operation with an anonymous denial. |
| [Endpoint](src/bin/policy-endpoint.rs) | Early screening from a public builder. A matching request is silent and an ordinary request receives a reply. |
| [Bundled registrar](src/bin/policy-registrar.rs) | Native Digest challenges, one accepted provisioning record that commits a binding, and a valid unbound account that receives 403. |
| [Stateful proxy](src/bin/policy-proxy.rs) | Native early screening followed by route authorization. The proxy silently discards the matching request, answers the anonymous protected request with 403, and forwards anonymous OPTIONS to the published route. |

The examples assert their wire outcomes and count one evaluation per received request or applicable route lookup. The ingress counters and the resolver observations are synchronous in-process evidence. [Application coverage and trust boundaries](../../docs/sip/SIP_POLICY_ADAPTERS.md)

## Two-node Edge staging

Run the local integration target to start two configured Edge nodes and
compare anonymous, Digest and screened traffic across reload and rollback.

```sh
cargo test --locked --manifest-path examples/Cargo.toml -p sip-policy-examples \
  --test edge_staging
```

The `policy-edge` executable runs a single configured service until
interrupted. It takes public bind, trunk bind, public backend and trunk
backend socket addresses. Set `RVOIP_EDGE_TRUNK_USER` and
`RVOIP_EDGE_TRUNK_PASSWORD` for the provisioned test credential. The
staging service binds and forwards to explicitly provisioned loopback
addresses. [Edge configuration, scope and results](../../docs/sip/SIP_POLICY_EDGE_STAGING.md)
