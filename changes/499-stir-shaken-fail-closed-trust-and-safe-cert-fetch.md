---
section: Security
breaking: false
---
`rvoip-stir-shaken` no longer trusts any certificate by default, and its
certificate fetch can no longer be pointed at internal addresses.

**Behaviour change.** A `ShakenVerifier` with no STI-CA trust anchors (the
`ShakenVerifierConfig::default()` case) now returns
`VerificationOutcome::BadChain` for every PASSporT; restore the old
behaviour with `ShakenVerifierConfig::default().danger_accept_any_certificate()`.
`ReqwestCertResolver` no longer follows redirects (allow them with
`with_max_redirects(n)`) and refuses non-public addresses (allow them with
`danger_allow_non_public_addresses(true)`). It fetches over https only and
ignores system proxies. With no host allow-list set, any public host is
allowed; an explicitly empty `with_allowed_hosts` list refuses every host.

`ShakenVerifier` now fails closed. With no trust anchors configured it
fetches nothing. Previously an empty trust store skipped chain validation,
so a PASSporT signed with any self-signed certificate verified as `Valid`
at any attestation level. Install anchors with
`ShakenVerifierConfig::with_trust_anchors`. The opt-out is also available as
`TrustStore::danger_accept_any_certificate()`. The verifier also checks the
`orig`/`dest` claims and `iat` freshness before it fetches the certificate,
so a stale or mismatched PASSporT never triggers a fetch.

`ReqwestCertResolver` treats the `info=` URL as untrusted. It refuses
loopback, private, link-local, unique-local, multicast, unspecified and
other non-public addresses, including IPv4-mapped and IPv4-compatible IPv6
forms. It checks the addresses it actually connects to, so DNS rebinding
does not get around the check. It applies a 2 s connect timeout and a 5 s
total timeout, and aborts a body over the 256 KiB cap while reading it
instead of after buffering it. New builder methods make each limit
configurable: `with_timeout`, `with_connect_timeout`, `with_max_redirects`
(every hop is re-validated), `with_allowed_hosts`, and
`danger_allow_non_public_addresses` for a certificate repository on a
private network.
