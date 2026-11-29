---
section: Security
breaking: false
---
`rvoip-stir-shaken` no longer trusts any certificate by default, and its
certificate fetch can no longer be pointed at internal addresses.

`ShakenVerifier` now fails closed. With no STI-CA trust anchors configured
(the `ShakenVerifierConfig::default()` case) it returns
`VerificationOutcome::BadChain` for every PASSporT and fetches nothing.
Previously an empty trust store skipped chain validation, so a PASSporT
signed with any self-signed certificate verified as `Valid` at any
attestation level. Install anchors with
`ShakenVerifierConfig::with_trust_anchors`. To get the old behaviour back
(for tests, or behind your own chain validation), call
`ShakenVerifierConfig::danger_accept_any_certificate()` or use
`TrustStore::danger_accept_any_certificate()`. The verifier also checks the
`orig`/`dest` claims and `iat` freshness before it fetches the certificate,
so a stale or mismatched PASSporT never triggers a fetch.

`ReqwestCertResolver` treats the `info=` URL as untrusted. It refuses
loopback, private, link-local, unique-local, multicast, unspecified and
other non-public addresses, including IPv4-mapped and IPv4-compatible IPv6
forms. It checks the addresses it actually connects to, so DNS rebinding
does not get around the check, and it ignores system HTTP proxies. It no
longer follows redirects, applies a 2 s connect timeout and a 5 s total
timeout, and aborts a body over the 256 KiB cap while reading it instead of
after buffering it. New builder methods make each limit configurable:
`with_timeout`, `with_connect_timeout`, `with_max_redirects` (every hop is
re-validated), `with_allowed_hosts`, and
`danger_allow_non_public_addresses` for a certificate repository on a
private network.
