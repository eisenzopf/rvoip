# SIP documentation

Documentation for the `rvoip` SIP stack (`rvoip-sip`, `rvoip-sip-dialog`,
`rvoip-sip-core`, `rvoip-sip-transport`, `rvoip-sip-proxy`,
`rvoip-sip-registrar`).

## Contents

- **[REMOTE_ENDPOINT_PROFILE.md](REMOTE_ENDPOINT_PROFILE.md)** — the bounded
  SIP Outbound/TLS and mandatory SDES-SRTP deployment contract for remote
  phones behind NAT, including affinity and release-evidence limits.
- **[SIP_CORE_STRONGER_TYPES_PROPOSAL.md](SIP_CORE_STRONGER_TYPES_PROPOSAL.md)** — proposal
  (for review, no code): typed parameter accessors, a lint against leaks, a
  tested parse-write-parse property and nightly fuzzing for `rvoip-sip-core`.
- **[SIP_RFC_COMPLIANCE.md](SIP_RFC_COMPLIANCE.md)** — the comprehensive SIP RFC
  compliance matrix: every SIP and SIP-adjacent RFC by number, with title,
  description, implementation status, and the **test/interop evidence** that
  attests to each claim. Use it to know what is supported today and for roadmap
  planning.

## Related (crate-local) docs

- [`crates/sip/rvoip-sip/docs/RFC_COMPLIANCE_MATRIX.md`](../../crates/sip/rvoip-sip/docs/RFC_COMPLIANCE_MATRIX.md)
  — authoritative **beta-claim** record (what release notes may claim).
- [`crates/sip/rvoip-sip/docs/SECURITY_POSTURE.md`](../../crates/sip/rvoip-sip/docs/SECURITY_POSTURE.md)
  — security non-claims (DTLS-SRTP, ICE, TURN).
- [`crates/sip/rvoip-sip/beta-report/`](../../crates/sip/rvoip-sip/beta-report/)
  — generated beta-gate reports (interop matrices, SIPp, baresip, perf) that
  back the attestations.

## Attestation basis

The compliance matrix is grounded in beta-gate report `20260616T014649Z`
(revision `2bd8c570`, all gates PASS). Reproduce with
`crates/sip/rvoip-sip/scripts/beta_gate.sh`.
