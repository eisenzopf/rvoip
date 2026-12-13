# rvoip-webauthn

WebAuthn/passkey adapter for RVoIP users-core. It wraps `webauthn-rs`, stores
completed passkeys in the users-core `EnterpriseIdentityStore`, and issues
users-core tokens after a successful passkey login.

## Multi-node deployments

Passkey credentials are durable and shared through the users-core database.
Ceremony state is not: each `WebauthnService` keeps the challenges it has
issued in its own process memory, with a short TTL (`ceremony_ttl`, default
five minutes), and never serialises or shares them. A ceremony can only be
finished on the node that started it.

If more than one node serves the WebAuthn endpoints, use sticky routing so the
`start_*` and `finish_*` requests of one ceremony reach the same node, for
example load-balancer session affinity on a cookie set when the ceremony
starts. The returned `ceremony_id` is a random UUID that does not say which
node issued it, so a load balancer cannot route on it alone. A `finish_*` call
that lands on another node, arrives after the TTL, or follows a restart fails
with `WebauthnAdapterError::UnknownCeremony`; the client starts a new ceremony.
