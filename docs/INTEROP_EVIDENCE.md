# SIP interoperability and release evidence

The full release path exercises `rvoip-sip` public APIs against independently
implemented peers. The exact peer versions, scenarios, transports, results, and
exclusions are recorded in signed qualification evidence; see the
[compatibility matrix](../crates/sip/rvoip-sip/docs/COMPATIBILITY_MATRIX.md).

Patch releases can explicitly use the [shorter release path](RELEASING.md#shorter-patch-release-step-by-step):
unit, integration, regression, example, and doc tests, including runnable
[TURN/ICE examples](TURN_ICE.md), without
benchmark, soak/load, or extended interoperability jobs. Each GitHub release
links its tested commit and gate results; a reduced patch report marks
performance qualification **NOT RUN**. The matrix below describes the full
qualification scope, not a claim that a patch run repeated it.

| Peer/tool | Status | Executed scope |
| --- | --- | --- |
| **Asterisk** | Release-gated | `Endpoint`, `StreamPeer`, and `CallbackPeer`; registration, calls/media, codecs, hold/resume, ring-cancel, RFC 4733 DTMF, rejection, and blind transfer over the documented UDP and TLS profiles |
| **FreeSWITCH** | Release-gated | The corresponding public-API, scenario, codec, and transport matrix |
| **Jambonz OSS 0.9.15** | Release-gated | Revision- and digest-pinned Jambonz SBC/registrar/RTPengine profile across the applicable public-API UDP/plain-RTP matrix |
| **SIPp** | Release-gated | Standards scenarios and bounded signaling-load profiles |
| **baresip** | Release-gated | External strict user-agent call against the RVoIP SIP listener |
| **Kamailio** | Release-gated | RFC 3261 transaction-stateful proxy in both hop orders over UDP, TCP, and TLS, plus registrar-proxy with an rtpengine media relay: registration, calls, AMR in all four framings, DTMF, SDES-SRTP |
| **OpenSIPS** | Release-gated | The same proxy matrix in both hop orders over UDP, TCP, and TLS, and the same rtpengine lab scope |

## SIP interoperability attestation

The strict full-beta gate requires an explicit PASS attestation for every
required independently managed peer below. The report generator binds each row
to the tested source tree, exact peer identity and configuration, selected
matrix, and hashed evidence; it refuses to produce a strict release-candidate
report if a required peer is missing, skipped, ambiguous, unpinned, or failing.

| Peer | Attested boundary | Required release evidence |
| --- | --- | --- |
| **Asterisk** | PBX/B2BUA call control and RTP media | Provider-specific all-PASS rows from the recorded API, scenario, codec, and security matrix, plus the exact local revision and configuration fingerprint |
| **FreeSWITCH** | PBX/B2BUA call control and RTP media | Provider-specific all-PASS rows from the recorded API, scenario, codec, and security matrix, plus the exact local revision and configuration fingerprint |
| **Jambonz OSS** | SBC/B2BUA, registrar, and anchored RTP media | Latest-version check, source and image pins, all-PASS applicable public-API UDP/plain-RTP matrix, and post-run cleanup |
| **Kamailio** | RFC 3261 transaction-stateful proxy interoperability | Digest-pinned peer, both hop orders, UDP/TCP/TLS, packet assertions, verified TLS evidence, and post-retention cleanup |
| **OpenSIPS** | RFC 3261 transaction-stateful proxy interoperability | Digest-pinned peer, both hop orders, UDP/TCP/TLS, packet assertions, verified TLS evidence, and post-retention cleanup |

Each [GitHub release](https://github.com/eisenzopf/rvoip/releases) says which
path it took and attaches its commands and results. The
[release notes](release/RELEASE_NOTES_NEXT.md) say the same for the current
version.

Historical full-release evidence, retained at its original versions:

- [Qualification report](../crates/sip/rvoip-sip/docs/BETA_RELEASE_REPORT.md) — exact versions, row counts, scenarios, hashes, PASS status.
- [Performance report](../crates/sip/rvoip-sip/docs/BETA_PERFORMANCE_REPORT.md).
- [RFC 7501/7502 benchmark report](../crates/sip/rvoip-sip/docs/releases/qualification/20261124T012650Z-45304004340/rfc7502-ietf-report.md): sustained Session Establishment Rates for published 0.5.0 on one c8i.4xlarge, reported in IETF format (R1 TLS 8,348 and R5 UDP 8,256 sessions/s without media; R2 TLS+SRTP 1,124 and R6 UDP+RTP 1,204 with media).
- [RFC evidence matrix](../crates/sip/rvoip-sip/docs/RFC_COMPLIANCE_MATRIX.md) and [security posture](../crates/sip/rvoip-sip/docs/SECURITY_POSTURE.md).
- [Interop plan](../crates/sip/rvoip-sip/docs/INTEROP_CI_PLAN.md) — the evidence boundaries.
- [Changelog](../CHANGELOG.md), [release notes](release/RELEASE_NOTES_NEXT.md) and the [0.4 migration guide](MIGRATING_0.4.md) — what changed in this release and how to upgrade from 0.3.

This is bounded interoperability evidence, not a claim of compatibility with
every version, module, configuration, transport, codec, or SIP extension, and
not carrier certification. Anything outside a stated qualification boundary
remains the application's responsibility to validate in its own deployment.

Developer-preview products document their own supported scope and gaps in
their crate READMEs. A published crate or Cargo feature is evidence of
availability, not a blanket production-readiness statement.
