# rvoip-sip Beta Compatibility Matrix

Date: 2026-11-24

This matrix is the beta release contract. `Supported` and `Interop tested`
entries have repeatable in-repo or external-peer evidence. `Partial`,
`Experimental`, `Not supported`, and `Post-beta` entries must not be marketed
as general beta capabilities.

The current full reference is the
[protected 0.5.0 qualification](BETA_RELEASE_REPORT.md), with exact executed
coverage in the [221-gate report](BETA_GATE_REPORT.md). It describes
`release-minor` run
[`45304004340`](https://github.com/eisenzopf/rvoip/actions/runs/45304004340)
(PASS) for clean tested commit `2ae9fa49c5903a3e947a53609ee3f7d64c71a013`,
published as [`v0.5.0`](https://github.com/eisenzopf/rvoip/releases/tag/v0.5.0).
206 gates ran on that exact commit in run
[`45274500898`](https://github.com/eisenzopf/rvoip/actions/runs/45274500898)
and were carried into the protected run by exact receipt reuse, 13 source and
report gates ran fresh in it, and 2 (`security.codeql-exact` and
`perf.rfc7502-release`) were reused from parent candidate
`81452a5fb8a5730d4e085dac0e110ca6f9e3af02`, which differs only in release
bookkeeping and version strings. The gate report marks every gate `fresh` or
`reused` and records each receipt's commit. A gate id in this document names a
gate that passed in that run. "Tests only" means the behavior is covered by
named unit or integration tests that run inside a crate-wide release gate (for
rvoip-sip, the `core.rvoip-sip` and `test.sip-integration` gates), but no gate
exercises it against an independent peer.

## Support Levels

| Level | Meaning |
|-------|---------|
| Supported | Implemented and covered by automated tests in this repo. |
| Interop tested | Supported plus validated against an external SIP peer or tool. |
| Partial | Some implementation exists, but beta behavior is incomplete or not fully tested. |
| Parser only | Syntax can be parsed/serialized, but higher-layer behavior is not claimed. |
| Experimental | Useful for labs or perf investigations, but not a beta support promise. |
| Not supported | Must fail clearly or remain unavailable. |
| Post-beta | Deliberately excluded from the beta contract. |

## Application API Surfaces

| Surface | Beta status | Evidence | Notes |
|---------|-------------|----------|-------|
| `Endpoint` | Supported | Rustdoc/examples gate, PBX `endpoint` rows in `pbx/matrix.tsv` | Preferred account-like API. |
| `StreamPeer` | Supported | Rustdoc/examples gate, PBX `stream_peer` rows, stream-peer integration tests | Best for scripts, tests, and simple clients. |
| `CallbackPeer` | Supported | Rustdoc/examples gate, PBX `callback` rows, callback integration tests | Best for IVR/server style apps. |
| `UnifiedCoordinator` | Supported | `rvoip-sip integration tests`, B2BUA/bridge examples, generated validation | Lower-level orchestration surface. |
| `SessionHandle` | Supported | Call-control, media, DTMF, hold/resume, transfer, and NOTIFY tests | Per-call control surface. |

## External SIP Peers

Asterisk 20.20.1 and FreeSWITCH 1.10.12 run the full public-API matrix in
`interop.asterisk-matrix` (223/223 cells) and `interop.freeswitch-matrix`
(208/208 cells), both on the tested `0.5.0` commit; see the
[repository README](../../../../README.md#sip-interoperability-and-release-evidence)
for their scope. Kamailio 6.1.3 and OpenSIPS 3.6 run the proxy rows
(`interop.remote-proxies.*`, 12/12 cells) and the registrar-proxy rtpengine
rows (`interop.proxy-pbx.*`, 32/32 Kamailio and 16/16 OpenSIPS cells), also on
the tested `0.5.0` commit. The Jambonz profile is listed here because its
exclusions are narrower than the PBX matrices.

| Peer | Profile | APIs | Covered scenarios | Status and limits |
|---|---|---|---|---|
| Jambonz OSS 0.9.15 | Real inbound/outbound SBC, registrar, Drachtio, Redis, MySQL, and RTPengine; source revisions and images are digest-pinned and latest-version checked | `Endpoint`, `StreamPeer`, `CallbackPeer` | Authenticated registration; PCMU/PCMA bidirectional calls; provisional/final signaling; hold/resume; RFC 4733 DTMF; CANCEL/487; rejection; RFC 3515 blind transfer with ordered NOTIFY; optional RFC 3892 Referred-By propagation; replacement INVITE; either-side BYE; cleanup | Interop tested on 0.9.15: `interop.jambonz-latest` (0.9.15 `sbc-inbound`/`sbc-outbound` were the upstream heads, checked fresh in the protected run), `interop.jambonz-up`, `interop.jambonz-matrix` (63/63 cells), and `interop.jambonz-down`, all PASS on the tested `0.5.0` commit. UDP/plain RTP only. G.729, AMR, TLS/SRTP, RVoIP-as-B2BUA, WebRTC, PSTN, application verbs, recording, HA, and load are excluded from this peer profile. |

This is a SIP/SDP/RTP interoperability claim about the exact open-source
profile above. It is not a claim about commercial Jambonz 10.x, hosted
jambonz.cloud, or the Jambonz application API.

## SIP Methods

| Method | Parser | Transaction/dialog | Public API | Beta status | Evidence |
|--------|--------|--------------------|------------|-------------|----------|
| INVITE | Supported | Supported | Supported | Interop tested | SIPp, Asterisk, FreeSWITCH, baresip, loopback tests. |
| ACK | Supported | Supported | Stack managed | Interop tested | INVITE lifecycle tests, SIPp traces, strict-UA run. |
| BYE | Supported | Supported | Supported | Interop tested | Cleanup tests, PBX matrix, SIPp. |
| CANCEL | Supported | Supported | Supported | Interop tested | `cancel_integration.rs`, ring-cancel PBX rows. |
| REGISTER | Supported | Supported | Supported | Interop tested | `registration_test.rs`, `register_423_retry.rs`, PBX registration rows. |
| OPTIONS | Supported | Supported | Supported | Supported | `options` send/response tests, SIPp scenario, and credentialed OOB auth retry test. Since `0.4.0`, OPTIONS keep-alive (`Config::options_keepalive_targets`, `Event::PeerReachabilityChanged`): tests only, `options_keepalive_integration.rs` and `tls_direct_routing_integration.rs::direct_routing_profile_runs_mutual_tls_srtp_and_options_keepalive` (two rvoip peers, mutual TLS). No peer gate. |
| re-INVITE | Supported | Supported | Supported | Supported | Hold/resume PBX rows, glare retry tests. RFC 4028 refresh re-INVITEs: `0.4.0` evidence is tests only (`SIP-4028-TIMER`); FreeSWITCH's refresh re-INVITEs toward rvoip are covered by the `session_timer` PBX rows (`P-4028-I1`), which passed in `0.5.0` (3/3 Asterisk and 3/3 FreeSWITCH rows, UDP). |
| UPDATE | Supported | Supported | Supported | Supported | Update send and session-timer coverage; outbound 491 completes the exact UPDATE attempt and does not emit `ReinviteGlare`. RFC 4028 refresh by UPDATE and `422`/Min-SE retry: `0.4.0` evidence is tests only (`SIP-4028-TIMER`); refresh by UPDATE in both directions with Asterisk and the `422`/Min-SE retry with FreeSWITCH are covered by the `session_timer` PBX rows (`P-4028-I1`), which passed in `0.5.0`. |
| PRACK | Supported | Partial | Stack managed | Partial | PRACK integration and dialog tests; broader PBX 100rel matrix pending. |
| REFER | Supported | Supported | Supported | Interop tested | Blind-transfer PBX rows, REFER/NOTIFY progress tests, and the Jambonz transfer profile (`interop.jambonz-matrix`). Since `0.4.0` REFER and every other in-dialog request use the peer's Contact as Request-URI (RFC 3261 §12.2.1.1): tests only, `in_dialog_request_target.rs`. |
| NOTIFY | Supported | Supported | Supported | Supported | REFER progress, subscription, and notify-send tests. |
| INFO | Supported | Supported | Supported | Supported | INFO auth retry and DTMF tests. |
| SUBSCRIBE | Supported | Partial | Supported | Partial | Subscription dialog tests and credentialed OOB auth retry test; event-package matrix incomplete. |
| MESSAGE | Supported | Partial | Supported | Partial | Message send/receive tests and credentialed OOB auth retry test; direct interop gate is not a beta headline. |
| PUBLISH | Parser only | Not supported | Not supported | Post-beta | Parser-only/non-claim until wired end to end. |

## Authentication

Developer-facing auth API and crate-boundary guidance is in
`crates/sip/rvoip-sip/docs/AUTHENTICATION.md`.

| Feature | Beta status | Evidence | Notes |
|---------|-------------|----------|-------|
| SIP Digest MD5 / MD5-sess | Supported | `auth-core` digest tests, REGISTER/INVITE/OOB auth retry tests, PBX registration rows | Common PBX baseline. |
| SIP Digest SHA-256 / SHA-256-sess | Supported | `auth-core` digest tests | Supported for challenge/response computation and validation. |
| SIP Digest SHA-512-256 / SHA-512-256-sess | Supported | `auth-core` digest tests and `SipDigestAuthService` tests | Unsupported algorithm tokens fail clearly rather than falling back to MD5. |
| `401 WWW-Authenticate` | Supported | REGISTER, INVITE, in-dialog, and OOB auth retry tests | Retries use `Authorization`. |
| `407 Proxy-Authenticate` | Supported | REGISTER 407, INVITE 407, and OOB 407 auth retry tests | Retries use `Proxy-Authorization`. |
| Digest `qop=auth` | Supported | REGISTER, INVITE, OOB, and server-side validation tests | Nonce-count is monotonic per nonce. |
| Digest `qop=auth-int` | Supported where the request body is available | `auth-core`, `SipDigestAuthService`, and MESSAGE OOB auth-int tests | MESSAGE and INVITE bodies are included in HA2 when offered. |
| Digest `stale=true` nonce recovery | Supported | INVITE 407 stale recovery and OOB stale recovery tests | Exactly one additional stale retry is allowed with a fresh nonce. |
| SIP Basic auth | Supported, explicit opt-in | `SipAuthService` unit tests and OOB MESSAGE retry tests | Legacy compatibility only. UAC/UAS reject cleartext Basic unless the caller explicitly opts in or the request is over `sips:`. |
| SIP Bearer auth | Supported | `SipAuthService` Bearer tests and OOB MESSAGE retry tests | UAC responds to Bearer challenges; UAS delegates validation to `auth-core` Bearer/JWT/JWKS/AAuth validators and exposes `AuthIdentity`. |
| IMS AKA / AKAv1-MD5 / AKAv2-MD5 | Provider-backed | Public `AkaClientProvider` / `AkaVectorProvider` API and challenge builders | AKA is negotiated as a Digest-family scheme. Production vector issuance/USIM/Milenage integration is supplied by the application/provider. |
| Multi-challenge negotiation | Supported | Composite-auth unit and OOB integration tests | UAC `SipClientAuth::any(...)` prefers AKA, then Bearer, then Digest, then Basic among configured compatible options. |

## Transport

| Feature | Beta status | Evidence | Notes |
|---------|-------------|----------|-------|
| UDP | Interop tested | SIPp, Asterisk, FreeSWITCH, and Jambonz matrices | Primary beta transport. |
| TCP | Interop tested | Transport/dialog tests; `interop.remote-proxies.{kamailio,opensips}.*.tcp` (PASS in `0.5.0`) | Proxy role only; no PBX or UA peer runs TCP in a release gate. |
| TLS client | Supported | TLS transport tests, TLS call integration, PBX TLS rows | Server validation and SNI are tested. |
| TLS server | Supported | TLS listener/call tests, PBX TLS rows | Requires cert/key configuration. |
| mTLS | Partial | TLS config validation and transport primitives | Broad external mTLS interop is not claimed. |
| WS | Partial | WebSocket transport round-trip tests; outbound-only `ws://` proxy flow (`Config::with_websocket_outbound`) loopback tests | Browser/WebRTC is post-beta. PBX WebSocket listener interop is not yet run. |
| WSS outbound | Partial | Outbound-only `wss://` loopback with server verification (`T-7118-W3`) | Opt-in through `Config::with_websocket_outbound`; external WSS server interop is not claimed. |
| RFC 3263 DNS | Supported | Resolver failover and Hickory tests | External DNS lab evidence remains useful. |
| IPv6 | Not audited | URI/parser support exists | Do not claim network-stack IPv6 interop until audited. |

## Media and Security

| Feature | Beta status | Evidence | Notes |
|---------|-------------|----------|-------|
| SDP RFC 8866 | Supported | SDP parser/builder tests, generated validation, SDP fuzz target | WebRTC attributes are parser/carry-through only unless wired higher. |
| SDP offer/answer RFC 3264 | Supported | Hold/resume, codec matching, glare tests | Advanced media changes are not beta-scoped. |
| RTP/RTCP RFC 3550 | Supported | RTP steady-state perf, audio round-trip, bridge round-trip | Full RTCP feedback matrix is not a beta claim. Since `0.4.0` periodic reports follow the RFC 3550 interval (five-second minimum, randomised) with a random per-session CNAME, and inbound RTCP is accepted only from the call's peer: tests only, rtp-core `session::tests::{periodic_report_interval_follows_rfc3550_under_paused_time, cname_is_random_per_session_and_names_no_user_or_host, neighbouring_calls_rtcp_is_dropped_and_leaves_stats_untouched}` (run by the rtp-core gates). Report exchange with Asterisk and FreeSWITCH passed in the `0.5.0` PBX matrices (`P-5761-I1`, `P-3605-I1`). |
| RTCP multiplexing RFC 5761 | Supported | `0.4.0`: tests only, `RTP-5761-MUX` in the [RFC matrix](RFC_COMPLIANCE_MATRIX.md). `0.5.0`: Asterisk `rtcp_mux` PBX rows (UDP and SDES-SRTP, 6/6 rows) and FreeSWITCH `rtcp_mux` PBX rows (UDP, 3/3 rows), `P-5761-I1`; Asterisk `rtcp_mux_declined` rows (6/6), `P-5761-I2` | New in `0.4.0`: every offer carries `a=rtcp-mux`; `Config::offer_rtcp_mux = false` restores the 0.3.x offer; `Config::rtcp_mux_required` adds `a=rtcp-mux-only`. A peer that declines mux gets no RTCP unless `rtcp_non_mux` is on. The `0.4.0` Asterisk/FreeSWITCH RTCP runs were a local diagnostic lab, not a release gate; `0.5.0` is the first protected qualification of the PBX rows. Each requires reports both ways and `rtt_ms` and `remote_*` from `media_quality()`; Asterisk must compute an RTT from rvoip's reports and FreeSWITCH must receive reports that echo its own SRs; the declined row requires that no RTCP reaches the PBX's RTP port. |
| RTCP on a separate port (non-mux) | Partial | `0.4.0`: tests only, `RTP-3605-NONMUX` in the [RFC matrix](RFC_COMPLIANCE_MATRIX.md). `0.5.0`: Asterisk `rtcp_non_mux` PBX rows (UDP and SDES-SRTP, 6/6 rows), `P-3605-I1` | New in `0.4.0`, off by default (`Config::rtcp_non_mux`): RTP port + 1 or the answer's `a=rtcp`, SRTCP under SDES-SRTP. Not available with DTLS-SRTP, ICE, or `rtcp_mux_required`. The PBX rows (RTCP both ways between the RTP + 1 ports, with the same rvoip and Asterisk RTT requirements) passed in `0.5.0`; FreeSWITCH has no non-mux row. |
| Media quality with peer reports | Supported | `0.4.0`: tests only, `media_quality_integration.rs`. `0.5.0`: the PBX RTCP rows above require `rtt_ms` and `remote_*` | New in `0.4.0`: `Event::MediaQualityChanged` carries local and peer-reported RTCP statistics on muxed or non-mux calls. Peer-reported values against Asterisk and FreeSWITCH passed in the `0.5.0` PBX RTCP rows. |
| PCMU/PCMA | Supported | Codec and RTP media tests | Available in the default build. |
| Wideband G.711 (PCMU/PCMA at 16 kHz) | Partial | Codec runtime and SDP offer/answer unit tests, the loopback `wideband_g711_call_integration.rs`, and one manual interop run: two rvoip IP phones calling each other through an AVM FRITZ!Box 6690 Cable (FRITZ!OS 8.51), with 5 kHz and 6 kHz tones received in both directions | Opt-in: list `120` (PCMA/16000) and/or `121` (PCMU/16000) in `Config::offered_codecs`. Matched by rtpmap on any dynamic payload type. Without an inbound trunk policy the answer prefers it over every other offered codec, Opus and AMR-WB included; set a policy to rank those above it. In the manual run the box accepted an offered `PCMU/16000` and offered `PCMA/16000` itself, converting between the legs at 16 kHz. Not a release-gated row. That box relays DTMF to IP phones as SIP INFO, which rvoip does not handle. |
| telephone-event DTMF | Supported | DTMF tests and PBX interop | RFC 4733 behavior must stay covered. |
| Comfort Noise PT 13 | Supported | Config validation and SDP/media tests | Requires `comfort_noise_enabled=true`. |
| Opus | Feature-gated | Real codec round trips plus SIP/RTP dynamic-payload tests | Requires the `opus` feature. |
| G.729 | Feature-gated | Codec, SDP, and media tests | Requires the `g729` feature. |
| AMR-NB | Feature-gated | Bit-exact against the 3GPP reference plus the normative sequences; RFC 4867 framing checked against Wireshark's dissector; loopback and SRTP call tests; PBX and proxy lab rows | Requires the `amr-nb` feature. Not part of the bounded SIP beta media claim. |
| AMR-WB | Feature-gated | Same evidence set as AMR-NB at 16 kHz, all 9 modes | Requires the `amr-wb` feature. Not part of the bounded SIP beta media claim. |
| G.722 | Not supported | Construction/negotiation rejection tests | RTP payload parsing metadata remains available. |
| SDES-SRTP | Partial | SRTP integration/negotiator tests and PBX rows where present | Limited to tested suites. SRTCP with Asterisk (mux and separate port) is covered by the TLS `rtcp_mux`/`rtcp_non_mux` PBX rows, which passed in `0.5.0`. |
| DTLS-SRTP | Post-beta | Explicit non-claim | Do not claim. |
| ICE/TURN/WebRTC browser | Post-beta | Explicit non-claim | STUN remains limited address discovery. |
| STIR/SHAKEN | Partial | STIR/SHAKEN crate tests and dialog identity tests | Library support, not certification. |
| Trace redaction | Supported | `trace_redaction.rs`, infra-common redaction tests | Redacts auth, tokens, identity headers, SDES keys, and ICE passwords. |

## Session and Deployment Configuration

| Feature | Beta status | Evidence | Notes |
|---------|-------------|----------|-------|
| RFC 4028 session timers | Supported (bounded) | Tests only: `SIP-4028-TIMER` (`T-4028-*`) in the [RFC matrix](RFC_COMPLIANCE_MATRIX.md); the session-timer targets need the `test-hooks` feature; in `0.5.0` they run in `core.rvoip-sip` and in `test.sip-integration`, which builds with the feature. Peer evidence: the Asterisk and FreeSWITCH `session_timer` PBX rows (`P-4028-I1`) passed in `0.5.0` | Conformance fixes in `0.4.0`: 90 s Min-SE floor, `422`/`Min-SE`, `refresher=uac` on refreshes, re-INVITE fallback, rejected refreshes keep the call. No SBC or proxy exercises session timers in a release gate. |
| Deployment profiles | Supported | Tests only: `deployment_profiles.rs` (field-level checks of every profile constructor), `tls_direct_routing_integration.rs` | New in `0.4.0`: `Config::public_server`, `carrier_trunk_udp`, `behind_nat`, `tls_direct_routing`; `carrier_sbc` and `proxy_rtpengine` now enable 1800 s session timers. A profile only sets documented defaults. `tls_direct_routing` is modelled on Teams Direct Routing SBC requirements and is not certified or tested against Teams. `behind_nat` inherits the remote-endpoint limit: no two-UA real-NAT release evidence. |

## Performance Profiles

| Profile | Beta status | Target | Notes |
|---------|-------------|--------|-------|
| General full-media | Beta target | Up to 2,000 CPS | Backed by three canonical clean passes plus the current monolithic and split one-hour soak configurations; no 24-hour claim is made. |
| Signaling-only tuned | Experimental | Above 2,000 CPS | Requires explicit tuning docs and caveats. |
| Tuned high-scale | Experimental | Near 10,000 CPS where proven | Not a general-user promise. |
