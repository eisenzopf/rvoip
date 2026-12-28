<div align="center">
  <img src="rvoip-banner.svg" alt="rvoip — the Rust real-time communications platform" width="50%" />

# rvoip

**A Rust library for building communications applications. SIP, RTP, WebRTC, QUIC/WebTransport/WebSocket conversations, Media over QUIC, and voice-AI agents share one call model, and the whole stack is in the box: no external SIP server, media server, or RTP engine to install and wire together.**

[![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](#license)
[![rvoip](https://img.shields.io/crates/v/rvoip.svg?label=rvoip&release=0.6.0)](https://crates.io/crates/rvoip/0.6.0)
[![rvoip-sip](https://img.shields.io/crates/v/rvoip-sip.svg?label=rvoip-sip&release=0.6.0)](https://crates.io/crates/rvoip-sip/0.6.0)
[![Facade API](https://img.shields.io/docsrs/rvoip/0.6.0?label=Facade%20API)](https://docs.rs/rvoip/0.6.0/rvoip/)
[![SIP API](https://img.shields.io/docsrs/rvoip-sip/0.6.0?label=SIP%20API)](https://docs.rs/rvoip-sip/0.6.0/rvoip_sip/)

[**Quick start**](#quick-start) · [**Which interface?**](#which-interface-should-i-use) · [**Build something**](#build-something) · [**How it fits together**](#how-it-fits-together) · [**Features**](#features-and-maturity) · [**Performance and interop**](#performance-and-interoperability) · [**For carriers**](docs/CARRIERS.md) · [**Changes**](CHANGELOG.md) · [**Upgrading to 0.6**](docs/MIGRATING_0.6.md)

</div>

---

rvoip is a library, not a server you deploy next to your application. It handles
signalling, media, codecs, NAT traversal and security for SIP, WebRTC and UCTP
(rvoip's own protocol for QUIC, WebTransport and WebSocket), so there is no
separate SIP proxy or media server to install.

## Quick start

### Make a call

You need only Rust. Everything runs on your own machine, with no PBX and no
account.

```toml
[dependencies]
rvoip-sip = "0.6.0"
tokio = { version = "1", features = ["full"] }
```

Bob answers, Alice dials, Alice hangs up:

```rust
use std::time::Duration;
use rvoip_sip::{Config, Endpoint, EndpointProfile};

#[tokio::main]
async fn main() -> rvoip_sip::Result<()> {
    let bob = tokio::spawn(async {
        let mut bob = Endpoint::builder()
            .name("bob")
            .profile(EndpointProfile::Custom(Config::local("bob", 5071)))
            .build()
            .await?;
        let incoming = bob.wait_for_incoming().await?;
        let call = incoming.answer().await?;
        call.wait_for_end(None).await?;
        bob.shutdown().await
    });

    tokio::time::sleep(Duration::from_millis(300)).await;

    let alice = Endpoint::builder()
        .name("alice")
        .profile(EndpointProfile::Custom(Config::local("alice", 5070)))
        .build()
        .await?;

    let call = alice
        .call_and_wait("sip:bob@127.0.0.1:5071", Some(Duration::from_secs(10)))
        .await?;
    call.hangup_and_wait(Some(Duration::from_secs(5))).await?;
    alice.shutdown().await?;
    bob.await.unwrap()
}
```

Or run the same program from a checkout:

```sh
git clone https://github.com/eisenzopf/rvoip.git && cd rvoip
cargo run -p rvoip-sip --example endpoint_local_call
```

### Answer calls on a server

`RvoipApp` takes callers over SIP, WebRTC and UCTP. Your code gets each one as a
`Call`, whichever way it arrived. This server accepts browser and SIP callers and
connects them to Alice's SIP phone:

```toml
[dependencies]
rvoip = { version = "0.6.0", features = ["app"] }
tokio = { version = "1", features = ["full"] }
```

```rust,no_run
use rvoip::app::*;

#[tokio::main]
async fn main() -> AppResult<()> {
    let app = RvoipApp::builder()
        .sip(
            SipConfig::bind("127.0.0.1:5060")
                .domain("example.local")
                .allow(Role::Caller, [Capability::Voice])
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", "change-me")]),
        )
        .webrtc(WebRtcConfig::ws("127.0.0.1:8081").allow(Role::Caller, [Capability::Voice]))
        .callers(CallerPolicy::only([Transport::Sip, Transport::WebRtc]))
        .users(UserPolicy::named(["alice"]))
        .on_call(|call| async move {
            println!("call over {:?}", call.caller().transport());
            let leg = call.connect_user("alice").await?;
            leg.ended().await;
            Ok(()) // returning hangs up the caller
        })
        .build()
        .await?;

    app.run().await
}
```

Register a SIP phone as `alice` with the server `127.0.0.1:5060`, then call in
from another one. `RvoipApp` is a developer preview.

## Which interface should I use?

| You are building | Use | Transports | Maturity |
| --- | --- | --- | --- |
| A SIP phone, or a scripted caller | [`rvoip-sip`](crates/sip/rvoip-sip): `Endpoint` | SIP | Beta-qualified |
| An IVR or another SIP server that answers calls | [`rvoip-sip`](crates/sip/rvoip-sip): `CallbackPeer` | SIP | Beta-qualified |
| A PBX, registrar, proxy, B2BUA or trunk gateway | [`rvoip-sip`](crates/sip/rvoip-sip): `UnifiedCoordinator` | SIP | Beta-qualified |
| A server that takes or places calls and connects people | [`rvoip`](crates/rvoip): `RvoipApp`, feature `app` | SIP, WebRTC, UCTP | Developer preview |
| An AI voice agent | `RvoipApp`, plus feature `vapi` (hosted) or `voip-3` (your own models) | SIP, WebRTC | Developer preview |
| WebRTC signalling and media on their own | [`rvoip-webrtc`](crates/webrtc/rvoip-webrtc): `WebRtcServer`, or `WebRtcClient` for a native client | WebRTC | Developer preview |
| UCTP over QUIC, WebTransport or WebSocket on its own | [`rvoip-quic`](crates/uctp/rvoip-quic), [`rvoip-webtransport`](crates/uctp/rvoip-webtransport), [`rvoip-websocket`](crates/uctp/rvoip-websocket) | UCTP | Developer preview |
| Your own transport, or routing none of these cover | [`rvoip`](crates/rvoip): `Orchestrator` | Any | Developer preview |

Not sure? If everything you connect to speaks SIP, use `rvoip-sip`. If browsers
or apps call in too, use `RvoipApp`.

**Choosing a transport**

- **SIP** for phones, PBXs and carriers.
- **WebRTC** for browsers. They need no plugin or SDK, only their built-in
  WebRTC support and rvoip's signalling (WebSocket, WHIP or WHEP).
- **UCTP** when you control both ends and want calls, chat and app messages in
  one protocol. Its clients are early: [`rvoip-client`](crates/rvoip-client)
  signals over QUIC but does not send audio for you, and the
  [JavaScript client](sdk/uctp-js/README.md) is for control messages only.

The [feature table](crates/rvoip/README.md#cargo-features) and the
[deployment bundles](docs/FEATURE_BUNDLES.md) list every Cargo feature.

## Build something

The [`examples/`](examples/) are numbered from simplest to most advanced, and
each one runs from a checkout.

### A SIP phone

Register an account on a PBX and place a call through it:

```rust,no_run
use std::time::Duration;
use rvoip_sip::{Endpoint, EndpointProfile, Result};

# async fn example() -> Result<()> {
let mut endpoint = Endpoint::builder()
    .name("alice")
    .account("1001")
    .password("secret")
    .registrar("sips:pbx.example.com:5061")
    .profile(EndpointProfile::AsteriskTlsSrtpRegisteredFlow)
    .build()
    .await?;

endpoint.register().await?;

let call = endpoint
    .call_and_wait("1002", Some(Duration::from_secs(30)))
    .await?;
call.send_dtmf('1').await?;
call.hangup_and_wait(Some(Duration::from_secs(5))).await?;
endpoint.shutdown().await?;
# Ok(())
# }
```

Examples: [`02-softphone-audio`](examples/02-softphone-audio),
[`03-register-to-pbx`](examples/03-register-to-pbx),
[`04-call-control`](examples/04-call-control) (hold and DTMF),
[`05-blind-transfer`](examples/05-blind-transfer),
[`06-attended-transfer`](examples/06-attended-transfer),
[`07-secure-call-srtp`](examples/07-secure-call-srtp) and
[`08-tls-transport`](examples/08-tls-transport). For a script that waits for one
event at a time, `StreamPeer` is an alternative to `Endpoint`
([`01-quickstart-p2p`](examples/01-quickstart-p2p)).

### An IVR

Answer calls and react to key presses:

```rust,no_run
use rvoip_sip::{CallHandlerDecision, CallbackPeer, Config, Result};

# async fn example() -> Result<()> {
let peer = CallbackPeer::builder(Config::local("ivr", 5120))
    .on_incoming(|call| async move {
        println!("incoming call from {}", call.from);
        CallHandlerDecision::Accept
    })
    .on_dtmf(|call, digit| async move {
        if digit == '0' {
            call.transfer_blind("sip:operator@127.0.0.1:5122").await?;
        }
        Ok(())
    })
    .on_ended(|call_id, reason| async move {
        println!("call {call_id} ended: {reason:?}");
        Ok(())
    })
    .build()
    .await?;

peer.run().await
# }
```

Example: [`09-ivr-server`](examples/09-ivr-server).

### A PBX, B2BUA or trunk gateway

Use `UnifiedCoordinator` with `server::b2bua` for routing, registration and media
bridging. Start from [`10-call-center-b2bua`](examples/10-call-center-b2bua), and
from [`15-sip-policy`](examples/15-sip-policy) to screen callers before they
reach your code. Carriers should read [For carriers](docs/CARRIERS.md).

### A server that connects calls

`RvoipApp` runs your handler once for each caller. This one asks the caller to
press a key, then either transfers them or records the call and brings in two
people:

```rust,no_run
use rvoip::app::*;

async fn answer(call: Call) -> AppResult<()> {
    let Some(key) = call.next_key().await else {
        return Ok(()); // the caller hung up
    };
    if key == '9' {
        call.transfer("sip:sales@example.com").await?; // the caller leaves for sales
        return Ok(());
    }
    let _recording = call.start_recording("calls").await?; // stops with the call
    let alice = call.connect_user("alice").await?;
    call.add_user("bob").await?; // now all three hear each other
    alice.ended().await;
    Ok(()) // returning ends the call for everyone
}
```

Pass it to the builder with `.on_call(answer)`. A `Call` can also `hold`,
`resume` and `send_dtmf`.

To place a call instead, use `dial`. You get the same `Call` once it is answered:

```rust,no_run
use rvoip::app::*;

# async fn remind(app: &RvoipApp) -> AppResult<()> {
let call = app.dial(Dial::sip("sip:bob@192.0.2.10")).await?;
call.connect_user("alice").await?.ended().await;
call.end(EndReason::Normal).await
# }
```

Good to know:

- These controls, `dial` and `add_user` are new in 0.6.1.
- `dial` calls SIP numbers only. Browsers connect to you.
- Browser callers cannot be transferred, and need the `opus` feature when there
  are three or more people on the call.
- Recordings go to a sink you register on `app.orchestrator()`. They cover the
  caller and anyone rung for the call, but not a user who was already connected
  to the app.

The [`rvoip` README](crates/rvoip/README.md#high-level-gateway-builder) covers
each of these, and [what `RvoipApp` does not do](crates/rvoip/README.md#what-rvoipapp-does-not-do).

### Browser callers with WebRTC

Browsers connect to `RvoipApp` with the WebRTC support they already have. Here a
visitor chats first and can then ask to be connected to Alice's SIP phone:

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

Example: [`12-customer-escalation-sip-webrtc`](examples/12-customer-escalation-sip-webrtc)
includes the web page. If you do not need `RvoipApp`, the
[`rvoip-webrtc` README](crates/webrtc/rvoip-webrtc/README.md) shows a server with
WHIP, WHEP and WebSocket signalling. For NAT traversal, see
[TURN and ICE](docs/TURN_ICE.md).

### Callers over UCTP

Add a UCTP listener to the same app. Every peer signs in with a bearer token that
your `BearerValidator` checks:

```rust,no_run
use std::sync::Arc;
use rvoip::app::*;
use rvoip::auth::BearerValidator;

# async fn run(validator: Arc<dyn BearerValidator>) -> AppResult<()> {
let app = RvoipApp::builder()
    .uctp(UctpConfig::websocket("127.0.0.1:9443", validator))
    .callers(CallerPolicy::only([Transport::Uctp]))
    .on_call(|call| async move {
        while let Some(message) = call.next_message().await {
            call.send_text(format!("You said: {}", message.text)).await?;
        }
        Ok(())
    })
    .build()
    .await?;

app.run().await
# }
```

`RvoipApp` serves UCTP over WebSocket, and needs TLS (`UctpConfig::tls`) on any
address that is not loopback. For QUIC or WebTransport, register that adapter on
an `Orchestrator`. The protocol is described in
[`CONVERSATION_PROTOCOL.md`](docs/CONVERSATION_PROTOCOL.md).

### An AI voice agent

`connect_agent` puts an AI agent on a call, and `connect_user` hands the caller to
a person. The agent keeps talking until the person answers. This handler falls
back to Alice if the agent fails:

```rust,no_run
use rvoip::app::*;
use rvoip::vapi::{VapiAdapter, VapiApiKey, VapiAssistant, VapiCallOptions, VapiConfig};

// Make one agent for the whole app.
fn hosted_agent(key: String, assistant_id: String) -> Result<Agent, Box<dyn std::error::Error>> {
    let vapi = VapiAdapter::new(VapiConfig::new(VapiApiKey::new(key)?))?;
    Ok(Agent::vapi(vapi, VapiCallOptions::new(VapiAssistant::saved(assistant_id))))
}

async fn answer(call: Call, agent: Agent) -> AppResult<()> {
    let agent = call.connect_agent(agent).await?;
    if agent.ended().await == AgentEndReason::Failed {
        call.connect_user("alice").await?.ended().await;
    }
    Ok(())
}
```

**Hosted agent.** `Agent::vapi`, with the `vapi` feature, uses an assistant hosted
by Vapi. Example: [`14-vapi-agent`](examples/14-vapi-agent) accepts SIP or WebRTC
callers. Without `RvoipApp`, use [`rvoip-vapi`](crates/extensions/rvoip-vapi)
directly. `connect_agent` is new in 0.6.1.

**Your own models.** `Agent::from_providers` uses the providers you register on
`app.orchestrator()`. [`rvoip-harness`](crates/extensions/rvoip-harness) has
interfaces for speech recognition, speech synthesis, dialog and recording, and
[`rvoip-vcon`](crates/extensions/rvoip-vcon) writes signed records of the
conversation. Example: [`11-ai-harness-demo`](examples/11-ai-harness-demo) runs
with scripted providers, so you need no model or API key.

### Contact-center platforms and broadcast

- SIP callers to Amazon Connect agents:
  [`13-sip-to-amazon-connect`](examples/13-sip-to-amazon-connect).
- One speaker to many listeners over Media over QUIC:
  [`rvoip-moq`](crates/moq/rvoip-moq).

## How it fits together

Every transport turns into the same objects, so an application written against
the conversation model does not care whether a leg arrived over SIP, a browser,
or QUIC. That is what lets one `Orchestrator` bridge them.

```text
┌───────────────────────────────────────────────────────────────────┐
│ Your application                                                  │
│ softphone · PBX · contact center · browser gateway · AI agent     │
└───────────────────────────────┬───────────────────────────────────┘
                                │  rvoip-sip  /  rvoip (+ features)
┌───────────────────────────────▼───────────────────────────────────┐
│ Shared conversation model  (rvoip-core)                           │
│ Orchestrator · Conversation · Session · Participant · Connection  │
│ routing · admission · bridges · media graph · events              │
└──────────────┬────────────────┬────────────────┬──────────────────┘
               │                │                │
        ┌──────▼──────┐  ┌──────▼──────┐  ┌──────▼───────────────┐
        │ SIP + RTP   │  │ WebRTC      │  │ UCTP                 │
        │ UDP/TCP/TLS │  │ ICE/DTLS    │  │ QUIC/WebTransport/WS │
        └──────┬──────┘  └──────┬──────┘  └──────┬───────────────┘
               └────────────────┼────────────────┘
                                │
             ┌──────────────────▼───────────────────┐
             │ Optional products and extensions      │
             │ Vapi · AI harness · vCon · MoQ        │
             │ Amazon Connect · identity · audit     │
             └───────────────────────────────────────┘
```

Words you will meet in the API:

- **Conversation** — the thing people are in together. It outlives any one
  connection.
- **Session** — one call or chat inside a conversation, with everyone who is
  on it.
- **Participant** — a human or an AI agent. Roles can change without moving connections.
- **Connection** — one transport leg: a SIP dialog, a browser peer connection,
  a UCTP session.
- **Stream** — the audio (or video, or data) flowing on a connection. Bridges
  join streams across connections, transcoding when codecs differ.

Adapters depend on the shared `ConnectionAdapter` trait; the core never
imports a transport. The [design docs](docs/) go deeper, starting with
[`INTERFACE_DESIGN.md`](docs/INTERFACE_DESIGN.md) and
[`CONVERSATION_PROTOCOL.md`](docs/CONVERSATION_PROTOCOL.md).

[`WORKSPACE_MAP.md`](docs/WORKSPACE_MAP.md) lists every crate.

## Features and maturity

| Product area | Available capabilities | Maturity |
| --- | --- | --- |
| **SIP telephony** | Endpoints, reactive servers, PBX/registrar/proxy building blocks, B2BUA bridging, call control, transfers, authentication, full RTP media | **Beta-qualified** |
| **Media and devices** | RTP/RTCP, SDES-SRTP, G.711, optional G.729/AMR/Opus/G.722, DTMF, OS microphone/speaker, resampling, jitter buffering, mixing primitives | Beta-qualified core + preview additions |
| **WebRTC** | WHIP/WHEP and WebSocket signaling, full-gather and trickle ICE, DTLS-SRTP, Opus/G.711, VP8, SCTP data channels, RFC 4733 DTMF | Developer preview |
| **UCTP substrates** | One conversation protocol over raw QUIC, WebTransport, or WebSocket, with capability negotiation and RTP datagram framing | Developer preview |
| **Media over QUIC** | MOQT draft-19 transport, native helper, embeddable relay, media-graph broadcast adapter | Developer preview |
| **Gateways and bridges** | SIP ↔ WebRTC ↔ UCTP routing, the `RvoipApp` builder, SIP-to-Amazon-Connect audio and screen pops | Developer preview |
| **Voice AI and conversation data** | Pluggable ASR/TTS/dialog/recording providers, native Vapi agents, signed vCons, Postgres vCon storage | Developer preview |
| **Identity and compliance** | Digest/Bearer, OIDC, Keycloak, LDAP, Redis, SAML, SCIM, WebAuthn, IMS AKA, STIR/SHAKEN, redacted audit and SIEM sinks | Beta-qualified SIP auth core + preview extensions |

**Beta-qualified** features are covered by the SIP release gate. **Developer
preview** features are implemented and published, but their APIs can change and
they are outside that gate. See [every capability in detail](docs/CAPABILITIES.md).

## Performance and interoperability

One rvoip 0.5.0 process on a 16 vCPU AWS c8i.4xlarge, measured with the RFC
7501/7502 benchmark. Later releases have not repeated it:

| Workload | Calls per second |
| --- | ---: |
| SIP over TLS, signaling only | 8,348 |
| SIP over UDP, signaling only | 8,256 |
| TLS + SRTP, G.711, 10 s calls | 1,124 |
| UDP + RTP, G.711, 10 s calls | 1,204 |

[Method, latency and limits](docs/PERFORMANCE.md)

`rvoip-sip` is tested against Asterisk, FreeSWITCH, Jambonz OSS 0.9.15, Kamailio,
OpenSIPS, SIPp and baresip in full release qualification. Patch releases can use
a shorter path that does not repeat those runs. This is evidence for specific
versions and scenarios, not carrier certification.
[What was tested, and the results](docs/INTEROP_EVIDENCE.md)

## Extensions

The 16 extension crates are optional and ship with every release, so you only
pull in the backends you use.

| Group | Extensions | Available capability |
| --- | --- | --- |
| **AI and conversation data** | [`rvoip-harness`](crates/extensions/rvoip-harness), [`rvoip-vapi`](crates/extensions/rvoip-vapi), [`rvoip-vcon`](crates/extensions/rvoip-vcon), [`rvoip-vcon-postgres`](crates/extensions/rvoip-vcon-postgres) | ASR/TTS/dialog/recording provider traits, native Vapi agents, signed vCon artifacts, Postgres storage |
| **Contact-center platforms** | [`rvoip-amazon-a2a`](crates/extensions/rvoip-amazon-a2a), [`rvoip-webex-byova`](crates/extensions/rvoip-webex-byova) | Amazon Connect external agents, Webex Contact Center virtual agents (experimental) |
| **Caller trust** | [`rvoip-stir-shaken`](crates/extensions/rvoip-stir-shaken) | STIR/SHAKEN PASSporT signing and verification (RFC 8224/8225, ATIS profiles) |
| **Authentication providers** | [`rvoip-oidc`](crates/extensions/rvoip-oidc), [`rvoip-keycloak`](crates/extensions/rvoip-keycloak), [`rvoip-ldap`](crates/extensions/rvoip-ldap), [`rvoip-redis`](crates/extensions/rvoip-redis), [`rvoip-ims-aka`](crates/extensions/rvoip-ims-aka) | OIDC discovery and validation, Keycloak, LDAP password verification, clustered auth/revocation/replay state, IMS AKA |
| **User lifecycle** | [`rvoip-saml`](crates/extensions/rvoip-saml), [`rvoip-scim`](crates/extensions/rvoip-scim), [`rvoip-webauthn`](crates/extensions/rvoip-webauthn) | SAML 2.0 service provider, SCIM 2.0 provisioning, WebAuthn/passkeys |
| **Audit and observability** | [`rvoip-audit`](crates/extensions/rvoip-audit) | Redacted JSONL and tracing sinks plus OTLP and SIEM exports (generic webhook, Splunk, Elastic/ECS, Microsoft Sentinel, Datadog) |

How they attach: `voip-3` on the facade brings in the harness, vCon, and the
identity surface; `vapi` and `sip-stir-shaken` are their own facade features;
everything else is a direct dependency.

```toml
rvoip = { version = "0.6.0", features = ["sip", "vapi", "sip-stir-shaken"] }
rvoip-keycloak = "0.6.0"
rvoip-redis = "0.6.0"
rvoip-audit = "0.6.0"
```

The contracts they implement live in
[`rvoip-auth-core`](crates/identity/auth-core),
[`rvoip-users-core`](crates/identity/users-core), and
[`rvoip-identity`](crates/identity/rvoip-identity).

## Upgrading

- [From 0.5 to 0.6](docs/MIGRATING_0.6.md), including the new names in 0.6.1
- [From 0.3 to 0.4](docs/MIGRATING_0.4.md)
- [Changelog](CHANGELOG.md) and [release notes](docs/release/RELEASE_NOTES_NEXT.md)

## Building and testing the workspace

```sh
git clone https://github.com/eisenzopf/rvoip.git
cd rvoip

# Build the default workspace members
cargo build

# Run a working SIP call
cargo run -p rvoip-sip --example endpoint_local_call

# Run the workspace test suite
scripts/test_all.sh
```

Feature-gated targets (codecs, DTLS-SRTP, generated compliance suites) only
build with their features on; use `--all-features` when you touch a gated
path. [`docs/RELEASING.md`](docs/RELEASING.md) describes the release train.

## Roadmap

Remaining major items, beyond the developer-preview products above:

- **SIP-over-QUIC** and **RTP-over-QUIC (RoQ)** transport profiles.
- Integrated multi-party **SFU/MCU** products beyond `Call::add_user` and the media primitives.
- Production graduation of **AAuth** as its standards work and deployment evidence mature.
- Deeper **AI participants** with multi-agent orchestration beyond today's provider harness.
- Additional qualification and release gates for the developer-preview products.

Planned work, with what exists and what is left for each item, is in
[`docs/ROADMAP.md`](docs/ROADMAP.md). Detailed engineering gaps are tracked in
[`docs/GAP_PLAN.md`](docs/GAP_PLAN.md) and bugs in [issues](https://github.com/eisenzopf/rvoip/issues).

## Contributing

- **Bugs:** open an issue with reproduction steps.
- **Feature requests:** use discussions or issues and describe the target product and compatibility expectations.
- **Pull requests:** workspace-wide tests run through `scripts/test_all.sh`.

<a id="license"></a>
## License

Licensed under the [MIT License](LICENSE).

<div align="center">

---

**Built in Rust** · [Facade API](https://docs.rs/rvoip/0.6.0/rvoip/) · [SIP API](https://docs.rs/rvoip-sip/0.6.0/rvoip_sip/) · [Examples](examples/) · [Issues](https://github.com/eisenzopf/rvoip/issues) · [Discussions](https://github.com/eisenzopf/rvoip/discussions)

</div>
