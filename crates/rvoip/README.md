# rvoip — universal real-time gateway facade

[![Crates.io](https://img.shields.io/crates/v/rvoip.svg?release=0.6.0)](https://crates.io/crates/rvoip/0.6.0)
[![Documentation](https://img.shields.io/docsrs/rvoip/0.6.0?label=docs)](https://docs.rs/rvoip/0.6.0/rvoip/)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)

`rvoip` is the facade for the workspace's shared conversation model and
transport adapters. It always provides the transport-independent
`Orchestrator` and the `Conversation`/`Session`/`Connection`/`Stream`/
`Message`/`Participant` types, defaults to the SIP product, and lets
applications opt into WebRTC, UCTP, Vapi voice agents, client,
application-builder, and conversation-extension surfaces.

> **Unified `0.6.0` release train.** The `sip` feature is the release-gated beta
> surface. Other facade features are available today as developer previews:
> they are implemented and published, but API-unstable or outside the SIP beta
> attestation. The `0.6.0` patch uses the regular correctness-test profile,
> including integration, regression, example, doc, and TURN/ICE tests.
> Benchmarks and extended external interoperability were not rerun. See the
> [release notes](../../docs/release/RELEASE_NOTES_NEXT.md) for exact evidence;
> historical full-beta reports retain their original versions and scope.
> Breaking changes remain possible before `1.0`.
>
> Upgrading from 0.3? Read the [0.4 migration guide](../../docs/MIGRATING_0.4.md),
> the [changelog](../../CHANGELOG.md) and the
> [release notes](../../docs/release/RELEASE_NOTES_NEXT.md).

## Which API to use

| You are building | Use |
| --- | --- |
| A server that takes callers over SIP, WebRTC or UCTP and connects them to people or agents | [`rvoip::app::RvoipApp`](#high-level-gateway-builder), feature `app` (developer preview) |
| A SIP phone, IVR, PBX, registrar, proxy, B2BUA or trunk gateway | [`rvoip::sip`](../sip/rvoip-sip), on by default (beta-qualified) |
| Something `RvoipApp` does not cover, or your own adapter | `Orchestrator`, always available |

`RvoipApp` is the recommended starting point for a cross-transport server. It
runs on an `Orchestrator`, which `app.orchestrator()` returns, so you can use
both. See [what it does not do](#what-rvoipapp-does-not-do) before you choose it.

## Quick start

The default feature is `sip`:

```toml
[dependencies]
rvoip = "0.6.0"
```

The shared orchestrator is available with every feature combination:

```rust
use rvoip::{Config, Orchestrator};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let orchestrator = Orchestrator::new(Config::default());

    // Construct enabled transport adapters and register them with:
    // orchestrator.register(adapter)?;

    let mut events = orchestrator.subscribe_events();
    while let Ok(event) = events.recv().await {
        // Route, bridge, or handle the conversation event.
        drop(event);
    }
    Ok(())
}
```

For the fastest path to a SIP endpoint, use
[`rvoip-sip`](../sip/rvoip-sip) directly. Its `Endpoint`, `StreamPeer`,
`CallbackPeer`, and `UnifiedCoordinator` APIs are also re-exported through
`rvoip::sip` when the default `sip` feature is enabled.

## Cargo features

This table mirrors `crates/rvoip/Cargo.toml`.

| Feature | On by default | Maturity | Enables |
| --- | :---: | --- | --- |
| `sip` | yes | **Beta-qualified** | SIP application and interop surface under `rvoip::sip` |
| `g729` | no | Developer preview | End-to-end G.729A/G.729AB media, SDP, RTP, and transcoding support; implies `sip` |
| `amr-nb` | no | Developer preview | End-to-end AMR narrowband media with RFC 4867 framing, DTX, and CMR; implies `sip` |
| `amr-wb` | no | Developer preview | The same for AMR wideband (G.722.2) at 16 kHz; implies `sip` |
| `amr` | no | Developer preview | Both AMR variants |
| `dtls-srtp` | no | Developer preview | SIP DTLS-SRTP keying with authenticated SDP fingerprints; implies `sip` |
| `opus` | no | Developer preview | End-to-end Opus media; requires libopus on the build host; implies `sip` |
| `all-codecs` | no | Developer preview | `g729` + `amr` + `opus` |
| `webrtc` | no | Developer preview | WebRTC interop adapter under `rvoip::webrtc` |
| `uctp` | no | Developer preview | UCTP protocol plus QUIC, WebTransport, and WebSocket adapters under `rvoip::uctp` |
| `vapi` | no | Developer preview | Vapi bidirectional WebSocket agent adapter under `rvoip::vapi` |
| `webex-byova` | no | Experimental | Webex Contact Center BYOVA virtual-agent transport under `rvoip::webex_byova` (WebSocket). gRPC is the crate's own `grpc` feature, which compiles Cisco's protobuf contract supplied at build time |
| `sip-policy` | no | Developer preview | Opt-in evaluator under `rvoip::sip::policy` in workspace builds. Implies `sip`. |
| `sip-stir-shaken` | no | Developer preview | STIR/SHAKEN signing/verification under `rvoip::stir_shaken`; implies `sip` |
| `voip-3` | no | Developer preview | `sip` + `webrtc` + `uctp` + vCon + identity + AI harness |
| `client` | no | Developer preview | Cross-transport SDK under `rvoip::client` |
| `app` | no | Developer preview | High-level SIP, WebRTC and UCTP gateway builder under `rvoip::app`. The UCTP listener is WebSocket only |
| `full` | no | Developer preview | `voip-3` + `vapi` + `amazon-a2a` + `webex-byova` + `sip-stir-shaken` + `client` + `app` + `dtls-srtp` + `g729` + `amr`. Excludes `opus`, which needs libopus on the build host — use `all-codecs` for that |

### Deployment bundles

The additive `bundle-*` features group those leaf features into recognizable
deployment shapes: SIP endpoint, carrier SIP, browser gateway, AI conversation
gateway, full pure-Rust, and full with native codecs. Every bundle is tested
independently with default features disabled, and CI verifies that the
pure-Rust bundle does not resolve the native `opus` crate.

See the machine-checked [feature bundle matrix](../../docs/FEATURE_BUNDLES.md)
for exact membership, codecs, system dependencies, maturity, and Cargo
examples. Advanced users can continue composing the leaf features above.

Examples:

```toml
# Shared conversation model plus SIP, WebRTC, UCTP, vCon, identity, and AI.
rvoip = { version = "0.6.0", features = ["voip-3"] }

# High-level cross-transport application builder.
rvoip = { version = "0.6.0", features = ["app"] }

# Broad deployment bundle and codecs.
rvoip = { version = "0.6.0", default-features = false, features = ["bundle-full-pure-rust"] }
```

The high-level SIP listener exposes the same fail-closed signalling, media,
and codec posture as the lower SIP runtime. Certificates and keys stay in
operator-managed files; configuration and debug output never contain their
contents:

```rust
use rvoip::app::{SipConfig, SipMediaSecurity};

let sip = SipConfig::bind("0.0.0.0:5060")
    .advertised_addr("203.0.113.10:5060".parse()?)
    .tls_listener(
        "0.0.0.0:5061".parse()?,
        "/run/secrets/sip-cert.pem",
        "/run/secrets/sip-key.pem",
    )
    .tls_advertised_addr("203.0.113.10:5061".parse()?)
    .tls_extra_ca("/run/secrets/carrier-ca.pem")
    .media_security(SipMediaSecurity::Required)
    .offered_codecs([0, 8, 101]);
# Ok::<(), Box<dyn std::error::Error>>(())
```

SIP-TLS listener startup refuses an incomplete or unreadable identity, strict
SRTP cannot be enabled without offering SRTP, and codec offers reject empty,
duplicate, or unavailable payload types. UDP, TCP, and WebSocket listener
enablement remains controlled by the lower `rvoip-sip::Config` surface. The
facade also exposes the listener's per-source request budget and admission
observer through `SipConfig::source_rate_limit(SipSourceRateLimit)` and
`SipConfig::ingress_observer(Arc<dyn SipIngressObserver>)`.

`full` means every **facade feature**, not every crate in the rvoip workspace.

## Module layout

| Module/path | Required feature | Source product |
| --- | --- | --- |
| `rvoip::{Orchestrator, Config}` | Always | [`rvoip-core`](../foundation/rvoip-core) |
| `rvoip::core_traits` | Always | [`rvoip-core-traits`](../foundation/rvoip-core-traits) |
| `rvoip::sip` | `sip` | [`rvoip-sip`](../sip/rvoip-sip) |
| `rvoip::stir_shaken` | `sip-stir-shaken` | [`rvoip-stir-shaken`](../extensions/rvoip-stir-shaken) |
| `rvoip::webrtc` | `webrtc` | [`rvoip-webrtc`](../webrtc/rvoip-webrtc) |
| `rvoip::auth` | `webrtc` | [`rvoip-auth-core`](../identity/auth-core) |
| `rvoip::uctp::{protocol, quic, webtransport, websocket}` | `uctp` | UCTP and substrate crates |
| `rvoip::amazon_a2a` | `amazon-a2a` | [`rvoip-amazon-a2a`](../extensions/rvoip-amazon-a2a) |
| `rvoip::webex_byova` | `webex-byova` | [`rvoip-webex-byova`](../extensions/rvoip-webex-byova) |
| `rvoip::vapi` | `vapi` | [`rvoip-vapi`](../extensions/rvoip-vapi) |
| `rvoip::{vcon, identity, harness}` | `voip-3` | Conversation-model extension crates |
| `rvoip::client` | `client` | [`rvoip-client`](../rvoip-client) |
| `rvoip::app` | `app` | Facade-owned application/gateway layer |

## Extension routing

Some extensions are re-exported by facade features; deployment-specific
providers stay separate so protocol applications do not pull in backends they
do not use.

| Need | How to enable | Crates |
| --- | --- | --- |
| vCon, identity surface, and AI-provider harness | `rvoip` feature `voip-3` | `rvoip-vcon`, `rvoip-identity`, `rvoip-harness` |
| Vapi-hosted voice agents over SIP or WebRTC | `rvoip` feature `vapi` | `rvoip-vapi` |
| STIR/SHAKEN | `rvoip` feature `sip-stir-shaken` | `rvoip-stir-shaken` |
| OIDC or Keycloak | Add directly | `rvoip-oidc`, `rvoip-keycloak` |
| LDAP, Redis, or IMS AKA authentication | Add directly | `rvoip-ldap`, `rvoip-redis`, `rvoip-ims-aka` |
| SAML, SCIM, or WebAuthn user lifecycle | Add directly | `rvoip-saml`, `rvoip-scim`, `rvoip-webauthn` |
| Redacted audit and SIEM exports | Add directly | `rvoip-audit` |
| Postgres vCon storage | Add directly | `rvoip-vcon-postgres` |

For example:

```toml
[dependencies]
rvoip = { version = "0.6.0", features = ["sip"] }
rvoip-keycloak = "0.6.0"
rvoip-redis = "0.6.0"
rvoip-audit = "0.6.0"
```

## Specialized workspace products

These products ship in the unified `0.6.0` train but are intentionally not
facade feature flags:

| Product | Crate | Why it stays separate |
| --- | --- | --- |
| Media over QUIC | [`rvoip-moq`](../moq/rvoip-moq) | MOQT transport/relay and broadcast deployments have their own runtime and security configuration |
| Amazon Connect | [`rvoip-amazon-connect`](../webrtc/rvoip-amazon-connect) | Optional AWS control-plane dependencies and Amazon Chime media |
| OS audio devices | [`rvoip-audio-device`](../media/rvoip-audio-device) | Optional CPAL/native device dependencies |
| Enterprise identity providers | [`crates/extensions`](../extensions) | Applications select only the identity, provisioning, and audit backends they operate |

## High-level gateway builder

Enable `app` to declare transports, roles, assignment, and callbacks through
one builder:

```toml
rvoip = { version = "0.6.0", features = ["app"] }
```

```rust,no_run
use rvoip::app::*;

# async fn run() -> rvoip::app::AppResult<()> {
let app = RvoipApp::builder()
    .webrtc(
        WebRtcConfig::ws("127.0.0.1:8081")
            .allow(Role::Caller, [Capability::Text, Capability::Voice]),
    )
    .sip(
        SipConfig::bind("127.0.0.1:5060")
            .domain("callcenter.local")
            .allow(Role::User, [Capability::Voice])
            .registrar_users([("alice", "password123")]),
    )
    .users(UserPolicy::named(["alice"]))
    .callers(CallerPolicy::webrtc_only())
    .router(AssignmentPolicy::fixed("alice"))
    .on_message(|call, msg| async move {
        call.send_text(format!("Alice received: {}", msg.text)).await
    })
    .build()
    .await?;

app.run().await
# }
```

Every caller gets a `Call` with its own Conversation and Session, which the app
releases when the call ends. `.max_calls(n)` limits how many run at once (1,000
by default); further SIP callers get `503 Service Unavailable`.

`on_message` is a shortcut for apps that only answer text. To control the whole
call, use `on_call` instead. It runs in the call's own task, so a slow or failing
handler affects no other call, and the caller is hung up when it returns:

```rust,ignore
.on_call(|call| async move {
    call.send_text("Welcome. Say agent to talk to someone.").await?;
    while let Some(message) = call.next_message().await {
        if message.text == "agent" {
            call.connect_user("alice").await?;
        }
    }
    Ok(()) // the caller has left
})
```

When the caller hangs up first, the handler has five seconds to finish;
`.hangup_grace(duration)` changes that.

### Place a call

`app.dial` calls a SIP phone and returns the same `Call` once it is answered:

```rust,no_run
use std::time::Duration;
use rvoip::app::{AppResult, Dial, RvoipApp};

# async fn remind(app: &RvoipApp) -> AppResult<()> {
let call = app
    .dial(Dial::sip("sip:bob@192.0.2.10").ring_timeout(Duration::from_secs(30)))
    .await?;
call.connect_user("alice").await?.ended().await;
call.end(rvoip::app::EndReason::Normal).await
# }
```

Use `Dial::context` with a `rvoip_sip::SipOriginateContext` for a caller ID, a
carrier login or a proxy. The call lasts until they hang up or you end it.
Browsers cannot be called; they connect to the app.

### Bring in more people

`connect_user` connects one user. `add_user` brings in another, and everyone
hears everyone:

```rust,no_run
# async fn handler(call: rvoip::app::Call) -> rvoip::app::AppResult<()> {
let alice = call.connect_user("alice").await?;
let bob = call.add_user("bob").await?;
alice.hang_up().await?; // the caller and bob go on
bob.ended().await;
# Ok(())
# }
```

A call with browser callers needs the `opus` feature for this, because rvoip
then mixes the audio itself.

### Connect an AI agent

`connect_agent` puts an AI voice agent on the call. `connect_user` hands the
caller to a person: the agent keeps talking until they answer, then leaves.

```rust,no_run
use rvoip::app::{Agent, AgentEndReason, AppResult, Call};

# async fn handler(call: Call, agent: Agent) -> AppResult<()> {
let agent = call.connect_agent(agent).await?;
if agent.ended().await == AgentEndReason::Failed {
    call.connect_user("alice").await?.ended().await;
}
# Ok(())
# }
```

`Agent::from_providers` uses the speech and dialog providers you registered on
`app.orchestrator()`. `Agent::vapi`, with the `vapi` feature, uses an assistant
hosted by Vapi.

### Control a call

```rust,no_run
use rvoip::app::{AppResult, Call};

# async fn handler(call: Call) -> AppResult<()> {
call.hold().await?;
call.resume().await?;
call.send_dtmf("1#").await?;

while let Some(key) = call.next_key().await {
    if key == '0' {
        // A blind transfer. On success the caller has left.
        call.transfer("sip:sales@example.com").await?;
        break;
    }
}
# Ok(())
# }
```

`call.start_recording("name")` records into a sink registered on
`app.orchestrator()`, and returns a `CallRecording` with `pause`, `resume` and
`stop`. A transport that cannot do what you ask returns an error.

### What `RvoipApp` does not do

- **Mute a caller.** The SIP, WebRTC and UCTP transports do not implement mute.
- **Transfer a WebRTC caller.** Browsers have no way to be told to call
  someone else. Use `connect_user` instead.
- **Queue calls, route by skill or track wrap-up.** `CallRouter` and
  `UserDirectory` are where you plug in your own.
- **Video, or calls that survive a restart.**

See the repository's
[`12-customer-escalation-sip-webrtc`](../../examples/12-customer-escalation-sip-webrtc)
example for a complete cross-transport application.

## Maturity boundaries

- SIP beta evidence does not qualify WebRTC, UCTP, MoQ, Amazon Connect, or
  extension products.
- SIP DTLS-SRTP is a separate feature-gated path from WebRTC's DTLS transport;
  neither broadens the maturity claim of the other surface.
- Published developer-preview crates are available to build with now, but do
  not carry a blanket production-readiness or API-compatibility guarantee.
- Product READMEs define exact supported scope, configuration, and non-claims.

## Documentation

- [Workspace overview and complete extension catalog](../../README.md)
- [Facade API](https://docs.rs/rvoip/0.6.0/rvoip/)
- [SIP API](https://docs.rs/rvoip-sip/0.6.0/rvoip_sip/)
- [SIP beta evidence](../sip/rvoip-sip/docs/)
- [Architecture and protocol design](../../docs/)
- [Changelog](../../CHANGELOG.md), [release notes](../../docs/release/RELEASE_NOTES_NEXT.md)
  and the [0.4 migration guide](../../docs/MIGRATING_0.4.md)

## License

Licensed under the [MIT License](../../LICENSE).
