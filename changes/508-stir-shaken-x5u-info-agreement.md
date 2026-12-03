---
section: Changed
breaking: false
---
`rvoip-stir-shaken`: `ShakenVerifier` now requires the PASSporT `x5u` header
to equal the `Identity` header's `info=` URI, as RFC 8224 §4.1 specifies
(exact string comparison). A PASSporT whose `x5u` is missing or names a
different URI is reported as `BadInfo` (436 Bad Identity Info) before any
certificate is fetched. With the default `VerificationPolicy::Annotate` the
call still proceeds and the application sees the outcome; only
`RequireValid` or `StrictReject` reject it. To turn the check off, build the
verifier with
`ShakenVerifier::new(resolver, config).danger_allow_x5u_info_mismatch(true)`.
