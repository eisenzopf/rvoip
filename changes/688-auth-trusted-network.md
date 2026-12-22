---
section: Breaking changes
breaking: true
---
A principal admitted by network location now says so.
`AuthenticationMethod` gains `TrustedNetwork` (`"trusted-network"`), and
`AuthenticatedPrincipal` gains `trusted_network: Option<IpNet>`, the configured
address range the request came from. A SIP listener's
`with_trusted_cidr` principal, including the app's `SipConfig::trusted_trunk`,
is now reported with method `TrustedNetwork` and its range, in the same way
`with_verified_mtls_peer` reports `MutualTls`. Its assurance is unchanged, and
the range is not part of `ownership_key`, so ownership checks behave as before.

To migrate:

- Add `trusted_network: None` to every `AuthenticatedPrincipal { .. }`
  literal, or start from `AuthenticatedPrincipal::anonymous()`.
- `AuthenticationMethod` is now `#[non_exhaustive]`: add a wildcard arm to
  exhaustive matches.
- Code that recognized a trusted-trunk caller by method `ApiKey` should check
  for `TrustedNetwork` instead.
- `IpNet` is re-exported as `rvoip_core_traits::identity::IpNet`.
