# What rvoip supports, in detail

The [README](../README.md#features-and-maturity) has the short version.

**Beta-qualified** means covered by the SIP release gate and its
interoperability, security, standards, performance, and soak evidence.
**Developer preview** means implemented and published, but API-unstable or
outside that attestation. A published crate or Cargo feature is evidence of
availability, not a blanket production-readiness statement.

## SIP application and signaling

| Capability | Maturity | Supported behavior | Start/evidence |
| --- | --- | --- | --- |
| Endpoint and server APIs | **Beta-qualified** | Outbound/inbound calls through `Endpoint`, scripted `StreamPeer`, reactive `CallbackPeer`, and lower-level `UnifiedCoordinator` | [`rvoip-sip`](../crates/sip/rvoip-sip) |
| Core dialog control | **Beta-qualified** | INVITE, ACK, BYE, CANCEL, REGISTER, OPTIONS, UPDATE, PRACK, REFER, SUBSCRIBE/NOTIFY, MESSAGE, and INFO within documented bounds | [RFC matrix](../crates/sip/rvoip-sip/docs/RFC_COMPLIANCE_MATRIX.md) |
| PBX/gateway building | **Beta-qualified** | Registrar bindings, stateful proxy primitives, B2BUA call-leg coordination, media bridging, custom SIP headers | [`10-call-center-b2bua`](../examples/10-call-center-b2bua) |
| Blind transfer | **Beta-qualified** | REFER-driven transfer and typed NOTIFY progress/final outcomes | [`05-blind-transfer`](../examples/05-blind-transfer) |
| Attended-transfer primitives | Developer preview | Consultation dialog identity, `Replaces` construction, REFER delivery, working orchestration example; not a complete RFC 3891 qualification | [`06-attended-transfer`](../examples/06-attended-transfer) |
| SIP transport | **Beta-qualified** | UDP, TCP, and TLS; plain SIP-over-WebSocket has bounded evidence | [`rvoip-sip-transport`](../crates/sip/sip-transport) |
| Secure WebSocket | Developer preview | WSS listener/lower-level support; outbound WSS dialing is not a SIP beta claim | [Transport README](../crates/sip/sip-transport/README.md) |
| Ingress protection | Developer preview | Per-source request budget and an admission observer on the SIP listener | [`rvoip-sip`](../crates/sip/rvoip-sip) |

## Media

| Capability | Maturity | Supported behavior | Start/evidence |
| --- | --- | --- | --- |
| RTP/RTCP and G.711 | **Beta-qualified** | PCMU/PCMA media delivery, RTCP receiver reports, telephone-event DTMF, hold/resume, bridging | [`rvoip-media-core`](../crates/media/media-core) |
| SDES-SRTP | **Beta-qualified** | Tested AES-CM/HMAC profiles with negotiated encrypted media | [`07-secure-call-srtp`](../examples/07-secure-call-srtp) |
| DTLS-SRTP for SIP | Developer preview | Feature-gated `dtls-srtp`: SAVPF and configurable DTLS-SRTP offers, authenticated SDP fingerprints | [Compatibility matrix](../crates/sip/rvoip-sip/docs/COMPATIBILITY_MATRIX.md) |
| NAT traversal | Developer preview | STUN-discovered advertised addresses, with the mapping learned on the live RTP socket | [`rvoip-sip`](../crates/sip/rvoip-sip) |
| G.729A/G.729AB | Developer preview | Fully integrated optional path: PT 18 SDP/Annex B negotiation, RTP encode/decode, G.711 transcoding, Asterisk/FreeSWITCH matrix coverage | [Compatibility matrix](../crates/sip/rvoip-sip/docs/COMPATIBILITY_MATRIX.md) |
| AMR-NB and AMR-WB | Developer preview | Bit-exact against the 3GPP reference over committed fixtures, RFC 4867 octet-aligned and bandwidth-efficient framing, DTX, CMR and mode negotiation, live calls through Asterisk, FreeSWITCH, Kamailio, OpenSIPS | [AMR status](../crates/media/codec-core/docs/AMR_IMPLEMENTATION_STATUS.md) |
| Opus and G.722 | Developer preview | Feature-gated codec/media support; Opus needs libopus on the build host | [`rvoip-media-core`](../crates/media/media-core) |
| OS audio devices | Developer preview | Microphone/speaker bridge, drift-free pacing, resampling, jitter buffering, mute-as-silence, VU metering | [`02-softphone-audio`](../examples/02-softphone-audio) |
| Conference mixing | Developer preview | Lower-level N-way/N-1 mixing and conference monitoring primitives | [Media README](../crates/media/media-core/README.md) |

## WebRTC, UCTP, MoQ, and integrations

| Capability | Maturity | Supported behavior | Start/evidence |
| --- | --- | --- | --- |
| WebRTC interop | Developer preview | WHIP/WHEP and WebSocket signaling, full-gather/trickle ICE, DTLS-SRTP, Opus/G.711, VP8, SCTP data channels, DTMF; mDNS and dual-stack browser candidates accepted | [`rvoip-webrtc`](../crates/webrtc/rvoip-webrtc) |
| TURN integration | Developer preview | External TURN server configuration; rvoip does not ship a hosted TURN service | [WebRTC scope](../crates/webrtc/rvoip-webrtc/README.md) |
| UCTP | Developer preview | Envelopes, state machines, capability negotiation, authenticated resource binding, conversation dispatch, RTP datagram framing | [`rvoip-uctp`](../crates/uctp/rvoip-uctp) |
| UCTP substrates | Developer preview | Raw QUIC, WebTransport (with origin allowlist), and WebSocket adapters | [`crates/uctp`](../crates/uctp) |
| Media over QUIC | Developer preview | MOQT draft-19 transport/native/relay packages plus media-graph broadcast integration | [`crates/moq`](../crates/moq) |
| Cross-transport app builder | Developer preview | Role/capability policy, assignment, callbacks, SIP, WebRTC and UCTP (WebSocket) listeners; outbound SIP calls, hold, DTMF, blind transfer, recording, AI agents, and calls with several people | [`rvoip::app`](../crates/rvoip/src/app.rs) |
| Amazon Connect | Developer preview | `StartWebRTCContact`, Amazon Chime WebRTC media, SIP-header contact attributes, G.711 ↔ Opus bridging, agent screen pops | [`13-sip-to-amazon-connect`](../examples/13-sip-to-amazon-connect) |
| Vapi voice agents | Developer preview | Native bidirectional μ-law/PCM raw-audio WebSocket sessions bridged to SIP or WebRTC legs; the agent is a distinct AI participant | [`rvoip-vapi`](../crates/extensions/rvoip-vapi) |
| Webex Contact Center BYOVA | Experimental adapter | `Transport::WebexByova` over Webex's WebSocket and gRPC protocols; Cisco JWS authentication, atomic admission, ordered unpaced media to agents such as Vapi; facade feature `webex-byova`; no live Cisco qualification yet | [`rvoip-webex-byova`](../crates/extensions/rvoip-webex-byova) |
| AI harness | Developer preview | Provider-neutral ASR/TTS/dialog/recording attachments with bounded, fenced lifecycle and in-process bridge handoff | [`rvoip-harness`](../crates/extensions/rvoip-harness) |

The WebRTC implementation of ICE and DTLS-SRTP is separate from the SIP beta
claim. UCTP and MoQ availability does not imply that SIP-over-QUIC or
RTP-over-QUIC has shipped.
