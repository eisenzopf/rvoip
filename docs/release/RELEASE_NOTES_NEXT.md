# rvoip 0.5.5 Release Notes

<!-- hand-written:summary:start -->
0.5.5 adds an application policy for inbound SIP OPTIONS, Webex BYOVA
playback controls, Vapi call recovery, harness mute, redacted secrets in
configuration, opt-in JWE for vCons, and links from vCons to Conversations and
recordings. It fixes AI provider teardown, makes per-tenant session admission
atomic, and removes a 45 ms audio hold after each received DTMF digit. The
API is unchanged apart from additions.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- **OPTIONS policy.** Answer inbound OPTIONS with `503` and `Retry-After`
  while the application is not ready, or automatically while draining. Without
  a policy, OPTIONS is answered `200 OK` as before.
- **AI teardown.** Detaching an AI attachment closes its ASR stream and
  cancels TTS playback, waiting up to a bounded timeout, instead of aborting
  it. A failed or slow close emits `Event::AiTeardownFailed`.
- **Session admission.** Per-tenant `max_concurrent_sessions` can no longer be
  exceeded by concurrent `start_session` calls, and
  `Orchestrator::tenant_session_usage` reports current use.
- **DTMF and audio.** A received RFC 4733 digit no longer delays the audio
  after it, and wideband calls negotiate DTMF on the 16 kHz clock.
- **Webex BYOVA.** New WebSocket playback framings (PCMU chunks, per-frame
  passthrough, headerless PCM16) and switches for DTMF collection and barge-in.
- **Vapi.** Look up, reattach and terminate an existing Vapi call, and read its
  redacted call reference.
- **Harness.** `mute` and `unmute` work on in-process AI connections.
- **vCon.** Opt-in JWE encryption (`jwe` feature), a signed
  `rvoip-conversation` extension that groups vCons by Conversation, and
  `Event::RecordingVconLinked` linking recordings to their vCon.
- **Secrets.** `rvoip-infra-common` adds `SecretString`, `SecretRef` and a
  redacted config view, with an opt-in strict mode for unknown keys.
- **UCTP.** Application-profile handlers can run concurrently on one
  connection (opt-in).
<!-- hand-written:highlights:end -->

Each change is listed under "Changes in this release" below.

## Release checks

This release uses `release-patch-smoke`: regular unit, integration, regression,
example, and doc tests; explicit direct ICE and TURN relay checks; formatting,
Clippy, feature-bundle builds, and package inventory checks. Final crate
archives are built and verified once by the protected publisher. Signed evidence binds
the complete selected gate set to the qualified source commit. See the
qualification record below and the GitHub release attachments for commands,
results, and fresh/reused evidence.

## Performance evaluation

**NOT RUN for 0.5.5.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.5.
General-user 10,000 CPS full-media capability remains outside this release's
claims.

## Interoperability

The extended Asterisk, FreeSWITCH, Jambonz OSS, Kamailio, OpenSIPS, and SIPp
release matrix was not repeated by this patch profile. Regular automated
integration tests remain included. Use the full release profile when that
extended qualification is required.

For context, the [published 0.5.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.5.0/docs/release/RELEASE_NOTES_NEXT.md)
describe the Jambonz OSS 0.9.15 profile: `Endpoint`, `StreamPeer`, and
`CallbackPeer` over UDP, PCMU/PCMA audio, DTMF, CANCEL, and transfer. Its
exclusions include G.729, AMR, TLS/SRTP, WebRTC, and PSTN. Those boundaries
remain historical; this patch does not claim a fresh execution or expand
them. The transfer `Referred-By` header remains optional.

## Compatibility

<!-- hand-written:compatibility:start -->
Every change is additive or opt-in; existing code compiles and runs
unchanged. A few default behaviours change:

- Detaching an AI attachment, or ending its Connection, now waits up to 5
  seconds for the provider's ASR stream to close before `AiDetached` is
  emitted. Set it with `Orchestrator::set_provider_teardown_timeout`.
- `max_concurrent_sessions` now counts Sessions from `Initiating` through
  `Ending`, not only `Active` ones, so a tenant at its limit can see a new
  start rejected slightly sooner. Lowering the limit no longer waits for live
  Sessions to drain.
- A local hangup always reports "Local hangup" as its end reason.
- Control characters in outgoing SIP `Reason` text are written as a space.
- A request whose UCTP application-profile handler panics now gets a `500`
  error reply instead of none.
- `rvoip-amazon-connect` pins aws-sdk-connect 1.227.0 and aws-smithy-types
  1.9.5.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- Application-profile handlers can run concurrently on one connection with `UctpCoordinatorCaps::application_handler_concurrency`. The default of `1` keeps the existing inline behaviour, so a cancellation sent during a long handler waits for it. Above `1`, each handler runs on its own task, is bounded by that limit (a request arriving with every slot taken gets `429`), and is dropped when the connection closes. A panicking handler now receives a `500` error reply instead of leaving its request unanswered. (#506)
- Wideband calls negotiate RFC 4733 DTMF on the 16 kHz clock. With
  telephone-event (`101`) and a 16 kHz codec (wideband G.711 `120`/`121`,
  AMR-WB `104`/`105`) in `Config::offered_codecs`, offers also carry
  `122 telephone-event/16000`, and answers keep the telephone-event format
  on the chosen codec's clock (RFC 4733 §7.1.1), on the payload type the
  offer used. DTMF is sent on the negotiated telephone-event payload type
  (new `DtmfTransmitter::with_payload_type` in `rvoip-media-core`), and
  received durations are read at its clock. Calls on 8 kHz codecs and the
  default configuration are offered and answered exactly as before. (#533)
- `rvoip-webex-byova` adds WebSocket playback controls. `Session::with_playback_framing`
  and `Session::with_answer_playback_framing` select a new `PlaybackFraming`:
  8,000-byte or fixed-size PCMU chunks, per-frame PCMU passthrough, and, with
  `wav-compat`, headerless PCM16/16 kHz. `with_stripped_wav_header` omits the
  WAV header while keeping WAV framing, and `with_dtmf_config` and
  `with_barge_in` turn off the DTMF collection settings and the per-prompt
  barge-in flag. `Session::audio_output`, `Session::playback_framing` and
  `MIN_PCMU_CHUNK_BYTES` are also new. `AudioOutput` and the default output are
  unchanged. (#536)
- `rvoip-infra-common` adds redacted secret handling to its configuration
  module. `SecretString` never shows its value in `Debug`, `Display` or
  serialized output, and it is zeroized on drop. `SecretRef` accepts a
  literal or `env:NAME`, where `NAME` takes precedence over a bounded
  `NAME_FILE` secret file. `redacted_view` gives an effective-config view
  that is safe to log. `ConfigLoader::with_strict_unknown_fields(true)` makes
  loading fail on unknown keys. Strict mode is off by default. (#537)
- `rvoip-vcon` can encrypt signed vCons with JWE behind a new opt-in `jwe` feature. It uses the General JWE JSON form from the vCon draft. You choose the key management algorithm (`RSA-OAEP`, `RSA-OAEP-256`, `A256KW`, `ECDH-ES+A256KW` or `dir`) and the content encryption (`A256CBC-HS512` or `A256GCM`).

  Decryption calls a key resolver that you supply, so you pick keys per tenant or per `kid` and handle rotation. It rejects oversized input before parsing it, and it rejects any tampering. Its error messages never include keys or plaintext. This first version supports one recipient per document, and default builds are unchanged. (#538)
- `rvoip-vapi` can now recover provider calls.
  `VapiAgentCall::external_reference` returns the Vapi call reference, which
  is redacted unless you reveal it explicitly. `VapiAdapter::get_call` looks a
  call up without creating one, and `VapiCallInfo::existing_call` rebuilds it
  for `attach_existing_agent`. `VapiAdapter::terminate_call` ends an existing
  call through Vapi's live control URL. Vapi does not support idempotent call
  creation, so `VapiCallOptions::with_operation_key` makes creation fail with
  `VapiError::IdempotencyUnsupported` before any request is sent.
  `VapiAdapter::supports_idempotent_create()` reports `false`. (#539)
- `rvoip-harness`: `mute` and `unmute` now work on an in-process AI
  connection. They previously returned `NotImplemented`. `Receive` silences
  the AI's output while the AI keeps hearing the caller. `Send` stops caller
  audio reaching the AI, and nothing is replayed after unmute. `Both` does
  both. Mute uses the same media fence as hold and resume, does not pause the
  AI session, and stays in effect across hold and resume.
  `InProcessAiMedia::is_output_muted` and `is_input_muted` report the current
  state to providers. (#540)
- Session vCons can now carry the `rvoip-conversation` extension (version 1). It lets a vCon from any channel (voice, chat, SMS, email or social) show which logical Conversation it belongs to, with no side database. The extension is named and versioned, and it does not use the reserved `group` field.

  Build the link with `rvoip_core::vcon::VconConversationLink::derive` from a per-tenant `ConversationLinkKey`, then add it with `encode_snapshot_with_conversation_link` or `apply_to`. The extension holds opaque, tenant-keyed handles for the Conversation and the Session, plus optional content hashes of related vCons. It never exposes local ids, and equal ids in different tenants cannot be linked. It is part of the signed payload. It still works when vCons are exported partially, out of order, redacted or amended. (#541)
- `Event::RecordingVconLinked` links each recording to its Session's finalized
  vCon. It is emitted once per recording started under the Session, right after
  that Session's `VconReady`, with the Session id, the Connections the recording
  tapped, and the same vCon handle. Applications no longer need their own
  Recording-to-Session index to correlate recordings with vCons. The cross-crate
  event stream carries it as `rvoip_core.recording_vcon_linked`. (#544)
- Inbound OPTIONS can now be answered `503 Service Unavailable`, with
  `Retry-After`, while the application is not ready. `rvoip-sip-dialog` adds
  `OptionsPolicy` and `OptionsReadiness` with `DialogConfig::with_options_policy`.
  `rvoip-sip` adds `Config::with_options_policy`, the opt-in
  `Config::with_options_unavailable_while_draining` (503 once a graceful
  shutdown or adapter drain starts), and matching `EndpointBuilder` setters.
  Without a policy, OPTIONS is answered `200 OK` exactly as before. (#547)

### Changed

- Dependency refresh for 0.5.5 with semver-compatible updates only, among
  them hyper 1.13, tonic 0.14.9, hickory 0.26.4, redis 1.8.3 and
  webauthn-rs 0.6.2. webauthn-rs 0.6.2 moves its crypto stack to
  crypto-glue 0.2, which takes `rsa` 0.9 out of the dependency graph.
  `rvoip-amazon-connect` now pins aws-sdk-connect 1.227.0 and
  aws-smithy-types 1.9.5. web-transport, metrics and sansio stay on their
  current major lines, so the public API is unchanged. (#534)
- The workspace now requires serde_json 1.0.157 or later, which fixes
  RUSTSEC-2026-0649 (`RawValue` deserialized from a `Map` skipped JSON
  validation) and RUSTSEC-2026-0650 (deeply nested input could overflow the
  stack when parsing a `Value`).

### Fixed

- A local hangup now always reports the end reason "Local hangup" in
  `CallEnded` and from `hangup_and_wait`. A peer that answered the BYE very
  quickly (loopback, LAN) could make it read "Local BYE", the reason for a
  BYE sent with `call.bye()`. (#531)
- Outgoing `Reason` headers no longer carry control characters from
  application text. Each run of CR, LF or another control character (HTAB
  excepted) in the `text` parameter or the protocol token is written as one
  space, so `SipReason::q850(16, Some("a\r\nb"))` goes out as
  `Q.850 ;cause=16 ;text="a b"` instead of splitting the header line.
  Values without control characters are unchanged. (#532)
- Detaching an AI attachment, or ending its Connection, now closes the ASR
  stream instead of aborting the attachment first. Teardown signals the
  attachment, cancels any in-flight TTS playback through the provider, and waits
  for `AsrStream::close` under a bounded timeout (default 5 seconds, set with
  `Orchestrator::set_provider_teardown_timeout`) before releasing the admission
  permit and emitting `AiDetached`. If the close fails or times out,
  `Event::AiTeardownFailed` is emitted first. Transcriptions now close their ASR
  stream the same way. (#542)
- Per-tenant `max_concurrent_sessions` admission is now atomic, so concurrent
  `start_session` calls can no longer exceed the limit. A Session holds its slot
  from `Initiating` through `Ending` and returns it exactly once when it ends or
  is removed. Lowering the limit no longer requires live Sessions to drain: new
  starts wait until usage is under it. `Orchestrator::tenant_session_usage`
  reports the configured limit, Sessions in use and slots available. (#543)
- A received RFC 4733 DTMF digit no longer delays the audio after it by one
  45 ms reorder hold on the inline receive path. The digit's sequence numbers
  are consumed by the playout buffer instead of being treated as lost packets.
  `InlineMediaSink` gains a provided `on_telephone_event` method; existing
  implementations are unaffected. (#545)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `e6df38b43e2d164ba7e1838a08a92f4bd1adcbce` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/47766700106): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.5` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
