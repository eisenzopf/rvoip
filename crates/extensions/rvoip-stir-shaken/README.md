# rvoip-stir-shaken

> ⚠️ **Experimental surface** (unified `0.4.x` release) — API-unstable; expect breaking changes before `1.0`.

STIR/SHAKEN (RFC 8224 / RFC 8225 / ATIS-1000074) signing and verification for rvoip

Part of the [**rvoip**](https://github.com/eisenzopf/rvoip) workspace (the "rvoip 3"
unified real-time-communications stack). Published so the
[`rvoip`](https://crates.io/crates/rvoip) facade can expose it behind the `sip-stir-shaken`
feature — see the [workspace README](https://github.com/eisenzopf/rvoip) and
`docs/INTERFACE_DESIGN.md` for how it fits into the architecture.

## Security defaults

- `ShakenVerifier` fails closed. With no STI-CA trust anchors it rejects
  every PASSporT (`BadChain`) without fetching anything. Install anchors
  with `ShakenVerifierConfig::with_trust_anchors(TrustStore::from_pem_bundle(..)?)`.
  `ShakenVerifierConfig::danger_accept_any_certificate()` restores the old
  behaviour of trusting any certificate; use it only in tests.
- `ShakenVerifier` requires the PASSporT `x5u` header to equal the
  `Identity` header's `info=` URI (RFC 8224 §4.1, exact string
  comparison). A missing or different `x5u` is reported as `BadInfo`
  before any certificate is fetched.
  `ShakenVerifier::new(resolver, config).danger_allow_x5u_info_mismatch(true)`
  turns the check off.
- `ReqwestCertResolver` fetches `https://` only, refuses loopback, private,
  link-local and other non-public addresses (checked when it connects, so
  DNS rebinding does not get around it), follows no redirects, and aborts a
  body over 256 KiB while reading it. Timeouts are 2 s to connect and 5 s in
  total. Each limit has a builder method (`with_max_bytes`, `with_timeout`,
  `with_connect_timeout`, `with_max_redirects`, `with_allowed_hosts`,
  `danger_allow_non_public_addresses`).

## License

Licensed under the MIT License — see [LICENSE](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).
