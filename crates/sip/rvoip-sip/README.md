# rvoip-sip

[![Crates.io](https://img.shields.io/crates/v/rvoip-sip.svg?release=0.5.11)](https://crates.io/crates/rvoip-sip/0.5.11)
[![docs.rs](https://img.shields.io/docsrs/rvoip-sip/0.5.11?label=docs)](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/)
[![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/eisenzopf/rvoip/blob/main/LICENSE)
[![Repository](https://img.shields.io/badge/github-eisenzopf%2Frvoip-24292f.svg)](https://github.com/eisenzopf/rvoip)
[![GitHub issues](https://img.shields.io/github/issues/eisenzopf/rvoip.svg)](https://github.com/eisenzopf/rvoip/issues)

`rvoip-sip` is the application-facing SIP session layer for RVoIP. It
coordinates dialog state, registration, media setup, call control, transfer,
DTMF, hold/resume, custom SIP headers, and app-visible events so Rust
applications can behave like programmable SIP endpoints without owning SIP
transaction or RTP details directly.

The published `0.5.0` release came from a strict, exact-source qualification.
Its generated [release report](docs/BETA_RELEASE_REPORT.md), [gate
ledger](docs/BETA_GATE_REPORT.md), and [performance
report](docs/BETA_PERFORMANCE_REPORT.md) are authoritative for the tested PBX,
proxy, SIPp, strict-UA, security, performance, and soak boundaries. The
[immutable qualification history](docs/releases/qualification/README.md)
retains prior releases and the detailed 0.5.0 performance evaluation.

What changed in this release: the [release notes](../../../docs/release/RELEASE_NOTES_NEXT.md)
and the [changelog](../../../CHANGELOG.md). Upgrading from 0.3? The
[0.4 migration guide](../../../docs/MIGRATING_0.4.md) covers the breaking
changes, including `#[non_exhaustive]` `Config`, the new `Event` variant and
the RTCP defaults.

## At a glance

| Need | Start with |
| --- | --- |
| Make calls from a softphone or PBX account | [`Endpoint`](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/api/endpoint/struct.Endpoint.html) |
| Write a sequential client, script, or test | [`StreamPeer`](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/api/stream_peer/struct.StreamPeer.html) |
| Build a reactive server, IVR, router, or queue | [`CallbackPeer`](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/api/callback_peer/struct.CallbackPeer.html) |
| Compose multiple call legs or a B2BUA | [`UnifiedCoordinator`](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/api/unified/struct.UnifiedCoordinator.html) |
| Control an active call | [`SessionHandle`](https://docs.rs/rvoip-sip/0.5.11/rvoip_sip/api/handle/struct.SessionHandle.html) |
| Check Asterisk, FreeSWITCH, Jambonz, Kamailio, or OpenSIPS status | [Interoperability status](#interoperability-status) |
| Bridge a SIP caller to a native Vapi WebSocket agent | [`rvoip-vapi`](#extensions-and-native-vapi-websocket-agents) |

Start with `Endpoint` unless you already know you need event-stream ownership,
callback dispatch, or custom multi-leg orchestration. The higher-level surfaces
are thin wrappers over `UnifiedCoordinator`, so applications can move down a
level without switching protocol stacks.

## Install

`rvoip-sip` uses the workspace minimum supported Rust version. The current MSRV
is **Rust 1.95**.

```toml
[dependencies]
rvoip-sip = "0.5.11"
tokio = { version = "1", features = ["full"] }
```

For repository development:

```sh
git clone https://github.com/eisenzopf/rvoip.git
cd rvoip
RUSTUP_TOOLCHAIN=1.95 cargo check -p rvoip-sip --all-targets
```

## Quick start

Run a local two-endpoint call first:

```sh
cargo run -p rvoip-sip --example endpoint_local_call
```

For a registered PBX account, the `Endpoint` facade keeps the application code
focused on account setup and call control:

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

See [`examples/endpoint/03_registered_account/main.rs`](examples/endpoint/03_registered_account/main.rs)
for the env-driven PBX account runner.

## Choose an API surface

| API | Use it for | Programming model |
| --- | --- | --- |
| `Endpoint` | Softphones, PBX accounts, demos, simple IVR legs | Account/profile builder plus call helpers |
| `StreamPeer` | Clients, scripts, softphones, integration tests | Sequential calls plus event waits |
| `CallbackPeer` | Servers, IVR, routing apps, queue-style apps | Closure builder or `CallHandler` callbacks |
| `UnifiedCoordinator` | Bridges, gateways, custom peer types, B2BUAs | Explicit session IDs and orchestration methods |
| `SessionHandle` | Per-call operations from any surface | Hangup, progress waits, DTMF, hold/resume, transfer, audio |

`SessionHandle` is the per-call control object shared by the peer surfaces. It
currently exposes deterministic teardown, answered/progress waits, RFC 4733
DTMF, hold/resume, blind transfer, REFER/NOTIFY lifecycle events, SDES-SRTP
state, feature-gated DTLS-SRTP state, typed per-call events, and
decoded/encoded audio frames.

Applications composing `SipAdapter` through `rvoip-core` may request a
per-connection codec change with `Orchestrator::renegotiate_media`. The SIP
adapter translates that request into a one-shot re-INVITE offer for the exact
dialog generation and returns only after the peer's SDP answer is committed.
The call's stable media and stream descriptor remain unchanged on rejection;
on success the existing stream updates both media pumps without changing its
identity or application channels. Codec preferences never mutate coordinator-
wide offer policy and therefore cannot bleed into concurrent calls.

## Media options

Two `Config` settings decide what a listener hears and what the far end can
measure about a call. Both default to the LAN/lab-friendly choice; the rustdoc
on `Config::playout` and `Config::rtcp_mux_required` is the full reference. A
third, `Config::audio_send_timeout`, bounds how long an outbound audio send
waits for room.

### Inbound jitter buffer (`Config::playout`)

`Config::playout: Option<PlayoutConfig>` puts each call's decoded inbound
audio on a local media clock. The buffer holds a short backlog, reorders
frames by RTP timestamp, conceals a lost frame by replaying the previous one
with a fading gain (then silence after a few frames), tracks remote clock
skew, and drains excess depth so burst jitter does not become permanent
latency. `None` forwards frames exactly as they arrive, gaps included.

| `PlayoutConfig` field | Default | Meaning |
| --- | --- | --- |
| `target_depth_frames` | `2` (~40 ms) | Backlog held before and during playout. |
| `max_depth_frames` | `10` (~200 ms) | Ceiling; older frames are dropped beyond it. |
| `max_consecutive_concealed` | `5` (~100 ms) | Lost frames concealed before switching to silence. |
| `adaptive` | `true` | Grow the depth with measured jitter, up to the ceiling. |

Depths are in frames (one RTP packet, 20 ms at the usual ptime). The cost is
added delay: about `target_depth_frames × ptime`, so ~40 ms at the default,
more while the adaptive depth has grown on a jittery route.

```rust
use rvoip_sip::{Config, PlayoutConfig};

let mut config = Config::on("trunk", "203.0.113.10".parse().unwrap(), 5060);
config.playout = Some(PlayoutConfig::default()); // production default
config.playout = Some(PlayoutConfig {
    target_depth_frames: 4, // ~80 ms for a jittery mobile route
    ..PlayoutConfig::default()
});
config.playout = None; // LAN / lab: pass-through
```

The internet-facing profiles (`Config::carrier_sbc`,
`Config::carrier_trunk_udp`, `Config::public_server`, `Config::behind_nat`,
`Config::proxy_rtpengine`, `Config::tls_direct_routing`) enable the default
policy; `Config::local`, `Config::on` and the LAN profiles leave it off. The buffer is applied to the SIP leg's `MediaStream` (the
`SipAdapter` / `rvoip-core` orchestrator path, which bridges and the `rvoip`
facade use). Direct PCM subscriptions such as
`UnifiedCoordinator::subscribe_to_audio` receive frames as decoded.

### RTCP (`Config::offer_rtcp_mux`, `Config::rtcp_non_mux`, `Config::rtcp_mux_required`)

Periodic RTCP sender/receiver reports reach a peer in one of two ways:

- **Multiplexed** (default): the offer and answer both carry `a=rtcp-mux`
  (RFC 5761) and RTCP shares the call's RTP port. rvoip offers `a=rtcp-mux`
  by default (`Config::offer_rtcp_mux`, default `true`) and accepts it
  whenever an offer carries it, so RTCP flows with every peer that supports
  mux. Set `offer_rtcp_mux = false` only for a peer that mishandles the
  attribute.
- **Separate RTCP port** (opt-in): with `Config::rtcp_non_mux = true`, a peer
  that declines mux gets RTCP from our RTP port + 1 to its RTCP port
  (`a=rtcp:` per RFC 3605, otherwise its RTP port + 1). Use it for PBXes and
  carriers without mux, such as Asterisk on default pjsip settings. It
  reserves a port pair per offered call, so a port range holds half as many
  calls, and it is ignored with ICE, strict mode and signalling-only media.
  SRTCP protects the RTCP port under SRTP; with DTLS-SRTP keying the RTCP
  port runs its own DTLS handshake (RFC 5764 §4.1) and stays closed until it
  completes. A failed RTCP handshake leaves the call's media running without
  RTCP.

With neither, a peer that declines mux gets a working call but **no RTCP
from rvoip**: no RTCP quality statistics on either side, and an SBC or PBX
that uses RTCP inactivity for dead-media detection may tear down a healthy
call. Nothing is ever sent to a peer's RTP port without negotiated mux.

`rtcp_mux_required = true` is the strict mode: offers carry `a=rtcp-mux` and
`a=rtcp-mux-only`, and a peer that declines mux fails negotiation.

RTCP reporting itself follows RFC 3550 (randomised interval with a
five-second minimum; `rtcp_reduced_minimum_interval` opts into the §6.2
reduced minimum), uses a random per-call CNAME, accepts reports only from the
call's peer, and sends VoIP-metrics XR only when `rtcp_xr_voip_metrics` is on
and the peer asked for it. Per-call quality, including the peer-reported
fields, is available from `UnifiedCoordinator::media_quality`; see
[`docs/MEDIA_QUALITY.md`](docs/MEDIA_QUALITY.md).

### Outbound audio back-pressure (`Config::audio_send_timeout`)

Audio an application sends with `AudioSender::send` or
`EndpointAudioSender::send` passes through a bounded per-call queue: nine
pending frames plus the one being sent, 200 ms of 20 ms audio. A producer
faster than real time, such as TTS or a file reader, fills it; `send` then
waits for room for up to `Config::audio_send_timeout` (default 60 ms, three
frame periods), so `for frame in frames { sender.send(frame).await? }` is
paced to what the call can take. If the queue stays full for the whole wait,
that one frame is refused with `SessionError::Timeout` and the stream stays
open; retry or drop it. `send_timeout(frame, timeout)` sets the wait per call
and returns the typed `AudioSendError::Overloaded { capacity_frames,
pending_frames }`; `try_send` never waits. A media failure or the end of the
call still ends the stream for good (`SessionError::MediaError` with
`failure_reason()`, or `SessionError::Other` after a hang-up).

### Choosing settings by deployment

Each row names a profile constructor on `Config`. A profile only fills in
documented defaults: every value it sets is a public field you can change
afterwards, and its rustdoc lists each field it sets.

| Deployment | Profile | `playout` | Session timers (RFC 4028) | Media / NAT | Signaling |
| --- | --- | --- | --- | --- | --- |
| Lab, CI, local dev | `Config::local` (`Config::local_lab` is an alias) | `None` | off | loopback | UDP/TCP |
| LAN PBX endpoint (Asterisk, FreeSWITCH) | `Config::lan_pbx` (`Config::freeswitch_internal` is deprecated in its favour) | `None` | off | advertised LAN address | UDP/TCP |
| TLS registration to Asterisk / TLS+SRTP to FreeSWITCH | `Config::asterisk_tls_registered_flow`, `Config::freeswitch_tls_srtp_reachable_contact` | `None` | off | SDES-SRTP required | TLS |
| Carrier/SBC you register with | `Config::carrier_sbc` | `Some(default)` | 1800 s, Min-SE 90 | public address, SDES-SRTP required | TLS client, RFC 5626 registered flow, outbound proxy |
| IP-authenticated SIP trunk | `Config::carrier_trunk_udp` | `Some(default)` | 1800 s, Min-SE 90 | public address, plain RTP | UDP, no REGISTER, outbound proxy = trunk SBC |
| Public-internet server (public or 1:1-NAT IP) | `Config::public_server` (chain `tls_reachable_contact` for TLS) | `Some(default)` | 1800 s, Min-SE 90 | public address, ICE Lite | UDP/TCP (+ TLS listener) |
| Endpoint behind NAT, remote softphone | `Config::behind_nat` | `Some(default)` | off | STUN, ICE Full, `rtcp_mux_required = true` | TLS client, RFC 5626 registered flow with CRLF keep-alive |
| SIP proxy + RTPengine | `Config::proxy_rtpengine` | `Some(default)` | 1800 s, Min-SE 90 | advertised address; the proxy drives RTPengine | outbound proxy |
| mTLS SBC peering (modelled on Teams Direct Routing; not certified or tested against Teams) | `Config::tls_direct_routing` | `Some(default)` | 1800 s, Min-SE 90 | public address, ICE Lite, SDES-SRTP required | TLS listener, mutual TLS, FQDN Contact, OPTIONS keep-alive every 60 s, no REGISTER |

Every profile offers `a=rtcp-mux`. `rtcp_mux_required` is `false` everywhere
except `Config::behind_nat`, and `rtcp_non_mux` is off everywhere. If the far
end declines mux (common for LAN PBXes and some carriers), set
`rtcp_non_mux = true` to keep RTCP flowing, or disable RTCP-based media
timeouts on that trunk. On mobile or Wi-Fi routes raise
`PlayoutConfig::target_depth_frames` to 3–4.

Session timers end a call whose far end disappeared without a BYE: as the
refresher rvoip re-sends UPDATE (re-INVITE if UPDATE fails) at half the
interval, and when a refresh fails or the peer's refresh never arrives it
sends `BYE` with `Reason: SIP;cause=408`. To watch a trunk or SBC peer,
list it in `Config::options_keepalive_targets`; `Event::PeerReachabilityChanged`
reports when it goes up or down.

rvoip-sip does not speak RTPengine's `ng` control protocol: with
`Config::proxy_rtpengine` the proxy anchors media and rewrites SDP.

The `rvoip` facade's `SipConfig` exposes the same buffer through `.playout()`
and `.disable_playout()`, and turns it on automatically for
`.trusted_trunk(...)` listeners.

## Examples

The examples are organized by developer surface in
[`examples/README.md`](examples/README.md).

| Scenario | Command |
| --- | --- |
| Local call through `Endpoint` | `cargo run -p rvoip-sip --example endpoint_local_call` |
| Local audio round trip | `cargo run -p rvoip-sip --example endpoint_audio_roundtrip` |
| Registered PBX account | `cargo run -p rvoip-sip --example endpoint_registered_account` |
| Sequential client/test API | `cargo run -p rvoip-sip --example stream_peer_basic_call` |
| Reactive auto-answer server | `cargo run -p rvoip-sip --example callback_peer_auto_answer_server` |
| Callback IVR pair | `./crates/sip/rvoip-sip/examples/callback_peer/03_builder_ivr/run.sh` |
| Unified B2BUA bridge | `./crates/sip/rvoip-sip/examples/unified/04_b2bua_bridge/run.sh` |
| Terminal softphone | `cargo run -p rvoip-sip --example sip_client` |
| Asterisk interop matrix | `./crates/sip/rvoip-sip/examples/pbx/run.sh --pbx asterisk --api all --scenario all` |
| FreeSWITCH interop matrix | `./crates/sip/rvoip-sip/examples/pbx/run.sh --pbx freeswitch --api all --scenario all` |
| Jambonz interop matrix | `./crates/sip/rvoip-sip/examples/pbx/run.sh --pbx jambonz --api all --scenario all --transport UDP` |

PBX interop setup, environment variables, and scenario coverage are documented
in [`examples/pbx/README.md`](examples/pbx/README.md). The terminal softphone
is documented in [`examples/sip_client/README.md`](examples/sip_client/README.md).

## Interoperability status

The latest archived release recorded fresh, revision-bound PASS evidence at commit
`77a99cd38a07641294cf7dc547146b115b135dc7` for Asterisk, FreeSWITCH, Jambonz,
SIPp, baresip, Kamailio, and OpenSIPS. Kamailio and OpenSIPS each passed both
adjacency orders (peer-first and rvoip-first) over UDP, TCP, and TLS
(`interop.remote-proxies.*`) plus the registrar-proxy matrix through an
rtpengine media relay (`interop.proxy-pbx.*`). The generated
[gate ledger](docs/BETA_GATE_REPORT.md) is the exact record for that commit;
the `0.5.11` patch does not rerun that extended external matrix. Its regular
unit, integration, regression, example, and doc tests are recorded separately
in the [release notes](../../../docs/release/RELEASE_NOTES_NEXT.md).

| Peer/tool | Status | Executed scope |
| --- | --- | --- |
| **Asterisk** | **Release-gated; matrix passed** (`interop.asterisk-matrix`) | `Endpoint`, `StreamPeer`, and `CallbackPeer` across registration, basic call, G.729A/G.729AB, hold/resume, ring-cancel, RFC 4733 DTMF, rejection, and blind transfer over UDP and TLS |
| **FreeSWITCH** | **Release-gated; matrix passed** (`interop.freeswitch-matrix`) | The same API, scenario, codec, and UDP/TLS matrix as Asterisk |
| **Jambonz OSS 0.9.15** | **Release-gated; prior matrix passed on 0.9.14** (`interop.jambonz-matrix`) | The same registered-user `Endpoint`, `StreamPeer`, and `CallbackPeer` scenario runner used for Asterisk and FreeSWITCH, across the applicable UDP SIP/SDP/RTP B2BUA matrix |
| **SIPp** | **Release-gated; standalone matrix passed** (`interop.sipp-matrix`) | 30, 100, 300, 1,000, and 2,000 CPS with 100% configured call completion |
| **baresip** | **Release-gated; strict-UA check passed** (`interop.strict-ua`) | External user-agent call against the rvoip SIP listener |
| **Kamailio** | **Release-gated; proxy matrix passed** | Proxy interoperability in both adjacency orders over UDP, TCP, and TLS (`interop.remote-proxies.kamailio.*`), plus the `Endpoint` all-scenario matrix through an rtpengine media relay with AMR passthrough required (`interop.proxy-pbx.kamailio.matrix`) |
| **OpenSIPS** | **Release-gated; proxy matrix passed** | The same adjacency-order, transport, and rtpengine AMR passthrough matrix as Kamailio (`interop.remote-proxies.opensips.*`, `interop.proxy-pbx.opensips.matrix`) |

The machine-bound [current gate ledger](docs/BETA_GATE_REPORT.md),
[compatibility matrix](docs/COMPATIBILITY_MATRIX.md), and [topology
profiles](docs/TOPOLOGY_PROFILES.md) define the exact claim; the
[0.3.2 gate record](docs/BETA_GATE_EXCEPTION.md) is historical. These results
do not imply carrier certification or untested peer-version/topology coverage.

## Capabilities

- SIP call setup and teardown with registration lifecycle support.
- INVITE, REGISTER, BYE, CANCEL, REFER, NOTIFY, INFO, PRACK, session timer,
  redirect, provisional response, and glare-retry paths covered by examples or
  regression fixtures.
- UDP and TLS SIP paths in the beta-candidate evidence set.
- RTP media sessions, bidirectional audio frames, RFC 4733 DTMF, SDES-SRTP,
  and feature-gated DTLS-SRTP negotiation state. DTLS-SRTP accepts both the
  `UDP/TLS/RTP/SAVP` and `UDP/TLS/RTP/SAVPF` profiles, and the offered
  `a=setup` role is selectable with `DtlsSetupRole` (`Actpass`, `Active`,
  `Passive`) through `Config::with_dtls_setup_role`. The exact supported and
  fail-closed boundaries are documented in
  [Crypto capability boundaries](docs/CRYPTO_CAPABILITIES.md).
- Per-call media quality: `UnifiedCoordinator::media_quality` and
  `SessionHandle::media_quality` return `MediaQualityStats` (local receive
  loss, jitter and MOS estimate, plus RTCP round-trip time and the peer's
  reported loss and jitter for our stream once RTCP flows), and
  `Config::media_quality_interval` publishes it periodically as
  `Event::MediaQualityChanged`. See [Media quality](docs/MEDIA_QUALITY.md).
- STUN-discovered RTP mapping: `Config::stun_server` runs an RFC 8489 probe
  from the call's own RTP socket (rtp-core `TransportStunClient`) so the
  public IP and port rendered in SDP match the media path. Discovery failure
  falls back to the local address, and a static `Config::media_public_addr`
  takes precedence when the mapping is already known.
- Listener per-source request budget:
  `SipListenerAuthPolicy::with_source_rate_limit(SipSourceRateLimit)` drops
  over-budget sources (keyed by IP, trusted trunks included) before any other
  admission check, and `with_ingress_observer(Arc<dyn SipIngressObserver>)`
  reports every `SipIngressEvent` with its `SipIngressOutcome` (`Admitted`,
  `Rejected`, or `Dropped`).
- Hold/resume, blind transfer, REFER/NOTIFY progress, attended-transfer
  primitives, and transfer outcome events.
- Builder-shaped outbound requests with custom headers, carry-through reports,
  header policy enforcement, body helpers, and SIP trace redaction hooks.
- B2BUA and gateway helpers under `server::*`, including bridge strategy,
  contact resolution, and transfer orchestration helpers.
- Performance recipes and tuning hooks for local labs, PBX media server
  profiles, and signaling-heavy test profiles.

## Current 0.5.0 release evidence

Protected run
[`45304004340`](https://github.com/eisenzopf/rvoip/actions/runs/45304004340)
qualified the exact published commit
`2ae9fa49c5903a3e947a53609ee3f7d64c71a013`, tagged
[`v0.5.0`](https://github.com/eisenzopf/rvoip/releases/tag/v0.5.0) and
published by run
[`45307505314`](https://github.com/eisenzopf/rvoip/actions/runs/45307505314):
**221/221 gates passed** and all 108 legacy release requirements were covered.
The gate ledger marks every gate `fresh` or `reused` and records the commit
each receipt was produced on:

- 206 gates ran on the tested commit itself in run
  [`45274500898`](https://github.com/eisenzopf/rvoip/actions/runs/45274500898)
  and were reused by exact definition, input, and environment digest match.
  They include every build, test, and Clippy gate, the Asterisk, FreeSWITCH,
  Jambonz, SIPp, strict-UA, Kamailio, and OpenSIPS matrices, the AMR rate
  sweep, browser DTMF, remote libsrtp, every performance, resiliency, and soak
  gate except the RFC 7502 benchmark, and the advisory and fuzz scans.
- 13 source-fingerprint, package-inventory, Jambonz upstream-check, and report
  gates ran fresh in the protected run.
- `security.codeql-exact` and `perf.rfc7502-release` were reused from parent
  candidate `81452a5fb8a5730d4e085dac0e110ca6f9e3af02`; the tested commit
  differs from it only in release bookkeeping and version strings.

| Evidence | Current record |
| --- | --- |
| Release disposition and provenance | [`docs/BETA_RELEASE_REPORT.md`](docs/BETA_RELEASE_REPORT.md) |
| Complete accepted-gate ledger | [`docs/BETA_GATE_REPORT.md`](docs/BETA_GATE_REPORT.md) |
| Performance observations | [`docs/BETA_PERFORMANCE_REPORT.md`](docs/BETA_PERFORMANCE_REPORT.md) |
| Detailed performance gate evaluation | [`current-performance-evaluation.md`](docs/releases/qualification/20261124T012650Z-45304004340/current-performance-evaluation.md) |
| RFC 7501/7502 benchmark report (IETF format) | [`rfc7502-ietf-report.md`](docs/releases/qualification/20261124T012650Z-45304004340/rfc7502-ietf-report.md) |
| Machine-readable performance evaluation | [`current-performance-evaluation.json`](docs/releases/qualification/20261124T012650Z-45304004340/current-performance-evaluation.json) |
| Evidence artifact index | [`current-performance-artifact-index.json`](docs/releases/qualification/20261124T012650Z-45304004340/current-performance-artifact-index.json) |
| Signed report manifest | [`QUALIFICATION_REPORT_ATTESTATION.json`](docs/QUALIFICATION_REPORT_ATTESTATION.json) |
| Immutable release archive | [`20261124T012650Z-45304004340`](docs/releases/qualification/20261124T012650Z-45304004340) |

The detailed evaluation records, on 16-vCPU AWS `m5.4xlarge` workers:

- three clean canonical runs of 65,000 calls each at a 2,000-CPS target
  (1,857.10 to 1,857.14 CPS achieved, ASR 1.0, setup latency p99 2.27 to
  2.29 ms);
- a high-density media burst at 160 CPS with full audio delivery (ASR 1.0, no
  timeouts, nothing retained after drain);
- a 60-minute monolithic soak at 30 active calls: 587/587 calls succeeded,
  0 errors, active-tail RSS growth 11.71 MB/h against a 15 MB/h limit;
- a two-hour split soak at 500 active calls: 19,655/19,655 calls succeeded and
  completed at the receiver, 0 errors, active-tail RSS growth 2.81 MB/h for
  the caller and -1.21 MB/h for the receiver against a 15 MB/h limit.

The SIPp standalone matrix passed at 30, 100, 300, 1,000, and 2,000 CPS.

`0.5.0` is also the first release gated on the RFC 7501/7502 benchmark
([`RFC7502_BENCHMARK.md`](docs/RFC7502_BENCHMARK.md)). The recorded Session
Establishment Rates in
[`rates.json`](perf-baselines/rfc7502/aws-usw2-c8i4xl-3xc8in24xl-0d3897eb-12299927/rates.json)
are R1 8,348, R5 8,256, R2 1,124, and R6 1,204 sessions/s on the pinned
testbed `aws-usw2-c8i4xl-3xc8in24xl-0d3897eb-12299927` (a c8i.4xlarge device
under test and three c8in.24xlarge callers in us-west-2a). The release lane
(`perf.rfc7502-release`, bench run
[`45221679416`](https://github.com/eisenzopf/rvoip/actions/runs/45221679416))
re-tested R1, R5, and R2 and confirmed them; its `WARN` verdict records that
the 1.05 R trials of R1 and R5 also passed (8,764 and 8,668 sessions/s), a
likely improvement to record after review. R6 is not re-tested by the release
lane. The full benchmark report, in IETF format, is
[`rfc7502-ietf-report.md`](docs/releases/qualification/20261124T012650Z-45304004340/rfc7502-ietf-report.md).
It covers the setup, every search trace, the RFC 6076 metrics, R4 overload and
recovery, and how the rates were re-scored.

All recorded performance policies passed. The exact measurements and claim
boundaries are in the linked reports; they are evidence for the tested
candidate and environment, not a performance SLA.

## Historical 0.3.2 exception evidence

The clean, unchanged full run recorded 106 PASS, 2 FAIL, and 0 SKIP results.
The project owner accepted one root policy deviation: high-density full-media
burst ASR was 0.9928 against the 0.995 requirement. The second failed record is
the reporting roll-up of that same miss, not an independent product failure.
All 16 selected PBX and interoperability gates passed.

| Area | Evidence |
| --- | --- |
| Full gate | `106 / 108` PASS, `2` FAIL, `0` SKIP; strict status NON-RC, release disposition APPROVED-WITH-EXCEPTION |
| PBX interop | Asterisk and FreeSWITCH all-API/all-scenario UDP/TLS matrices passed |
| Proxy targets | Kamailio/OpenSIPS de-scope audit passed; external proxy interop was not executed |
| Strict UA | baresip strict-UA matrix passed |
| SIPp standalone | 30, 100, 300, 1,000, and 2,000 CPS passed with 100% configured call completion |
| Security | dependency advisory audit and parser fuzz smoke passed |
| Canonical 2K | Three source-identical passes; `65,000 / 65,000` calls and ASR `1.0` in each run |
| Monolithic soak | 3,600 seconds, `587 / 587` calls, retained objects `0`, active audio receivers `0`, RSS gate `12.7 MB/hr` against `15 MB/hr` |
| Accepted deviation | High-density full-media burst `17,871 / 18,000`, ASR `0.9928`; all 129 failures were answer timeouts and non-timeout errors were zero |

For the exact claim boundaries and immutable evidence, see:

- [`docs/BETA_RELEASE_EXCEPTION.md`](docs/BETA_RELEASE_EXCEPTION.md)
- [`docs/BETA_GATE_EXCEPTION.md`](docs/BETA_GATE_EXCEPTION.md)
- [`docs/BETA_PERFORMANCE_EXCEPTION.md`](docs/BETA_PERFORMANCE_EXCEPTION.md)
- [`docs/BETA_RELEASE_CHECKLIST.md`](docs/BETA_RELEASE_CHECKLIST.md)
- [`docs/COMPATIBILITY_MATRIX.md`](docs/COMPATIBILITY_MATRIX.md)
- [`docs/RFC_COMPLIANCE_MATRIX.md`](docs/RFC_COMPLIANCE_MATRIX.md)
- [`docs/SECURITY_POSTURE.md`](docs/SECURITY_POSTURE.md)
- [`docs/TOPOLOGY_PROFILES.md`](docs/TOPOLOGY_PROFILES.md)
- [`docs/INTEROP_CI_PLAN.md`](docs/INTEROP_CI_PLAN.md)

## Extensions and native Vapi WebSocket agents

`rvoip-sip` stays focused on the SIP product, but it composes with all 14
optional workspace extension crates through the `rvoip` facade and shared
orchestrator.

| Group | Companion extensions |
| --- | --- |
| AI and conversation data | [`rvoip-harness`](../../extensions/rvoip-harness), [`rvoip-vapi`](../../extensions/rvoip-vapi), [`rvoip-vcon`](../../extensions/rvoip-vcon), [`rvoip-vcon-postgres`](../../extensions/rvoip-vcon-postgres) |
| Caller trust | [`rvoip-stir-shaken`](../../extensions/rvoip-stir-shaken) |
| Authentication providers | [`rvoip-oidc`](../../extensions/rvoip-oidc), [`rvoip-keycloak`](../../extensions/rvoip-keycloak), [`rvoip-ldap`](../../extensions/rvoip-ldap), [`rvoip-redis`](../../extensions/rvoip-redis), [`rvoip-ims-aka`](../../extensions/rvoip-ims-aka) |
| User lifecycle | [`rvoip-saml`](../../extensions/rvoip-saml), [`rvoip-scim`](../../extensions/rvoip-scim), [`rvoip-webauthn`](../../extensions/rvoip-webauthn) |
| Audit and observability | [`rvoip-audit`](../../extensions/rvoip-audit) |

New in 0.3.2, `rvoip-vapi` is a native Rust `ConnectionAdapter` for Vapi's
bidirectional raw-audio WebSocket transport. It can attach directly to an
active SIP or WebRTC caller connection, originate the Vapi agent, bridge
full-duplex μ-law 8 kHz or PCM 16 kHz audio, expose typed events and
control/context messages, and supervise both sides of teardown. No
third-party telephony intermediary is required between rvoip and Vapi.

Enable the facade integration with:

```toml
rvoip = { version = "0.5.11", features = ["sip", "vapi"] }
```

See the complete [`rvoip-vapi` README](../../extensions/rvoip-vapi/README.md),
the runnable [`14-vapi-agent`](../../../examples/14-vapi-agent) server, and the
[full extension catalog](../../../README.md#extensions). The adapter and other
extensions remain developer-preview unless their own documentation states a
narrower qualification.

## Validation and operations

Local development checks:

```sh
RUSTUP_TOOLCHAIN=1.95 cargo check -p rvoip-sip --all-targets
crates/sip/rvoip-sip/scripts/beta_gate.sh --local
crates/sip/rvoip-sip/scripts/beta_gate.sh --security
```

Full external evidence requires the local PBX, SIPp, strict-UA, and performance
dependencies used by the gate script:

```sh
crates/sip/rvoip-sip/scripts/full_beta_release.sh
```

The wrapper prepares and strictly validates the Homebrew Docker/Colima stack,
both local PBX lab directories, the three canonical 2K evidence runs, every
external interop dependency, the literal-all performance configuration, and
packaged release reporting before it invokes the full gate.

Operational references:

- [`docs/SIGNALING_PERFORMANCE_ARCHITECTURE.md`](docs/SIGNALING_PERFORMANCE_ARCHITECTURE.md)
  for the sharded lookup, consolidated deadline, compact retention, bounded
  batch, generation-fencing, and other SIP-stack comparison rationale.
- [`docs/BENCHMARKING.md`](docs/BENCHMARKING.md) for reproducible performance
  test shapes and artifact conventions.
- [`docs/TUNING.md`](docs/TUNING.md) for runtime profile and deployment
  tuning guidance.
- [`docs/INTEROP_CI_PLAN.md`](docs/INTEROP_CI_PLAN.md) for PBX, SIPp, and
  strict-UA runner expectations.
- [`docs/release/RELEASE_NOTES_NEXT.md`](../../../docs/release/RELEASE_NOTES_NEXT.md) and the
  [0.4 migration guide](../../../docs/MIGRATING_0.4.md) for what changed in
  this release and how to upgrade.

## Early SIP screening

Enable the `sip-policy` feature on `rvoip-sip` or the `rvoip` facade. Use
`Config::with_sip_ingress_policy` to install the screen on the coordinator's
UDP, TCP and TLS receive paths before the listeners start.

```rust
use std::sync::Arc;
use rvoip_sip::{Config, IngressPolicy, policy::{PackError, PolicyEngine, PolicyPack}};

fn with_ingress_screen(config: Config, pack: PolicyPack) -> Result<Config, PackError> {
    let engine = Arc::new(PolicyEngine::compile(pack)?);
    Ok(config.with_sip_ingress_policy(IngressPolicy::new(engine, "public-sip")))
}
```

The configured paths share the adapter's listener ID and counters. Retain an
adapter clone to read the counts, or use individual transport options for
separate listener labels. The coordinator-wide policy takes precedence over
screens in the TCP and TLS flow configs. Enforced ingress discards happen before SIP traces,
transactions and incoming-call events. [Transport setup and screening order](../sip-transport/README.md#early-sip-screening)

### New-call overload admission

Use `Config::with_sip_new_call_admission` to enable the existing gate for
new dialog-forming INVITEs. The early SIP screen runs first. The transaction
matcher still handles requests belonging to existing transactions. A matched
CANCEL, ACK or BYE can complete while the new-call gate sheds fresh INVITEs.

Read `UnifiedCoordinator::new_call_admission().stats()` to distinguish
`invite_packets`, `invite_transactions` and `decisions`. The packet count
includes each eligible INVITE that reached admission, including retransmissions.
The transaction count records successful new dialog-forming INVITE transaction
allocations. `decisions` counts gate verdicts while admission is enabled.
A stateless rejection creates no server transaction. The ingress policy
adapter counts screened-out SIP packets.

With automatic TLS admission, the reader attaches the deciding gate's
identity to each request it admits. Dispatch accepts that receipt for the
same gate instance. A TLS request passed by an application hook without
that receipt still goes through dispatch admission. The TLS reader keeps up
to 4,096 recent decisions for 32 seconds so exact retransmissions can retain
the first decision and rejected peers can ACK the stateless 503. If the
replay cache is full, a request without a stored decision continues to
transaction dispatch for matching and admission.

## Bind verified Digest credentials to trunks

With `sip-policy`, add `SipDigestPolicyBindings` to the tenant's `SipListenerAuthPolicy` before starting the coordinator or adapter. Set the credential realm and account from provisioning. After native Digest verification, the new listener binding supplies the trunk's canonical issuer, tenant and subject to the application.

```rust,ignore
use rvoip_sip::{policy::ProvisionedTrunk, SipDigestPolicyBindings, SipListenerAuthPolicy};

let trunk = ProvisionedTrunk::new("edge", "tenant-a", "trunk-west")?;
let bindings = SipDigestPolicyBindings::new()
    .with_account("edge.internal", "sip-account-west", trunk)?;
let listener = SipListenerAuthPolicy::authenticated_for_tenant("tenant-a", auth_service)?
    .with_digest_policy_bindings(bindings.clone())?;
```

An accepted Digest credential without a binding receives 403. The listener rejects provisioning for a different tenant. A binding follows the verified account across source address changes. Route authorization uses the canonical identity and still requires the destination's applicable grant.

Use `bindings.stats()` for counts of initial challenges, stale nonce challenges, invalid proofs, bound credentials and verified credentials without an applicable binding. Clones of the original bindings share counters. Legacy wire challenges and authentication audit events remain available. [Verified TLS and WSS trunk bindings](../sip-transport/README.md#bind-verified-certificates-to-trunks)

## Authorize bundled REGISTER writes

With `sip-policy`, pass a `SipRegistrationPolicy` to `UnifiedCoordinator::start_registration_server_with_policy` or its remote-endpoint equivalent. Provision the realm and account, then resolve the canonical address of record and supply a grant for `RouteOperation::Register`. Install a pack with `RequireRoutePermission` in Enforce mode. The bundled registrar issues and verifies its own Digest challenge. A policy denial returns 403 before preparing any contact, flow or storage mutation.

The bundled registrar and stateful proxy supply these route hooks. Endpoint, stream and callback builders can use early screening. Their automatic 3xx handling and REFER or transfer-leg helpers are outside the proxy route hook. Applications that own registration storage or originate a new call from an application-handled target can call `PolicySnapshot::authorize_operations` before their side effect. [Stateful proxy authorization](../sip-proxy/README.md#route-authorization)

## Feature flags

| Flag | Status |
| --- | --- |
| default | Empty default feature set used by the beta release baseline. |
| `event-history` | Optional retained event inspection for debugging and tests. |
| `persistence` | Experimental persistence hooks; applications must validate their own storage behavior. |
| `generated-validation` | Development and CI validation for generated SIP messages. |
| `dev-insecure-tls` | Local test-only TLS convenience; never enable for deployed systems. |
| `g729` | Optional G.729A/G.729AB media support with PT 18 SDP and Annex B `fmtp` negotiation. Also forwards `rvoip-core/g729` so the core media graph can transcode bridged legs. |
| `amr-nb` | Optional AMR narrowband media support with RFC 4867 payload framing, DTX, CMR, and `mode-set`/`octet-align` negotiation. |
| `amr-wb` | The same for AMR wideband (G.722.2) at 16 kHz. Also forwards `rvoip-core/amr-wb` so the core media graph can transcode bridged legs. |
| `amr` | Both AMR variants. |
| `opus` | Optional Opus media support; requires libopus on the build host. |
| `opus-sim` | Deprecated compatibility alias for `opus`; selects the same real backend. |
| `all-codecs` | `g729` + `opus` + `amr`. |
| `dtls-srtp` | SIP DTLS-SRTP keying over the call's RTP socket with SHA-256 SDP fingerprint binding. |
| `perf-tests` | Opt-in performance gate and benchmark support. |
| `dhat` | Heap profiling support for `examples/profiling/dhat_*.rs`. |
| `tokio-console` | Tokio console support for profiling examples; requires `RUSTFLAGS="--cfg tokio_unstable"`. |
| `test-hooks` | Test-only fault injection (`SipAdapter::inject_media_failure_for_test`) and second-scale RFC 4028 session timers (`Config::session_timer_allow_short_intervals_for_testing`); absent from ordinary builds. |
| `perf-infra-memory-diagnostics` | `perf-tests` plus `rvoip-infra-common` memory diagnostics for targeted investigation runs. |
| `perf-media-diagnostics` | `perf-tests` plus `rvoip-media-core` perf diagnostics. |
| `perf-media-memory-diagnostics` | `perf-tests` plus `rvoip-media-core` memory diagnostics. |
| `perf-rtp-memory-diagnostics` | `perf-tests` plus `rvoip-rtp-core` memory diagnostics. |
| `perf-call-setup-diagnostics` | `perf-tests` plus the hidden `call_setup_diag` state-machine instrumentation. |
| `perf-system-allocator` | Perf-only allocator A/B switch that disables the mimalloc global allocator. |

## Known limits

- The current qualification passed every gate, but PASS applies to the exact
  tested commit, commands, peers, and environment; it is not a broad
  production-readiness claim.
- Carrier SBC readiness is partial and not certified.
- Kamailio/OpenSIPS plus rtpengine are release-gated only in the proxy matrix
  recorded in the gate ledger (both adjacency orders over UDP, TCP, and TLS,
  plus the rtpengine AMR passthrough run); other proxy versions, images, and
  topologies are not claimed.
- WebRTC/browser interop and TURN remain outside the SIP beta claim unless
  separately completed and tested. Outbound SIP over WebSocket
  (`Config::with_websocket_outbound`, `ws://` or `wss://`) is covered by
  loopback tests; interop with PBX WebSocket listeners is not claimed. SIP DTLS-SRTP is a distinct
  feature-gated capability introduced in 0.5.0 whose claim is bounded by protected
  release evidence.
- The default full-media performance claim is bounded to the documented
  beta release profiles and artifacts. Higher tuned-profile results need
  their own topology, hardware, configuration, and caveats.
- Blind transfer is validated; attended transfer is exposed as primitives
  rather than a full consultation-call workflow.

## Contributing

Use the public issue tracker for bugs, interop gaps, and documentation problems:
[`github.com/eisenzopf/rvoip/issues`](https://github.com/eisenzopf/rvoip/issues).
When reporting SIP interop behavior, include the peer, transport, media
security mode, relevant SIP trace, and the smallest command or example that
reproduces the behavior.

## License

Licensed under the MIT license, See the repository
[`LICENSE`](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).
