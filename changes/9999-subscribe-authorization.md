---
section: Security
breaking: false
---
Inbound SUBSCRIBE requests are now admitted by a policy, and the subscriptions
they create are freed when they end. Before, any party that could reach a
`UnifiedCoordinator` (or a `rvoip-sip-dialog` `SubscriptionManager`) got
`200 OK` for the `presence`, `dialog`, `message-summary` and `refer` event
packages with up to a one-day `Expires`, and the subscription dialog stayed in
memory after it was unsubscribed, expired or terminated, so a stream of
anonymous SUBSCRIBEs grew memory without bound.

The new `Config::sip_subscription_policy` (`rvoip-sip`), also
`DialogConfig::subscription_policy` and `SubscriptionManager::set_policy`
(`rvoip-sip-dialog`), takes a `SubscriptionPolicy`. Its default rejects every
new subscription with `403 Forbidden` and keeps no state, caps a granted
`Expires` at 3600 seconds, and holds at most 1024 subscriptions, 64 per source
IP, answering `503` with `Retry-After` beyond a cap. An in-dialog SUBSCRIBE now
refreshes the existing subscription, and `Expires: 0` removes it; neither
creates a second dialog. Applications can decide each request with
`SubscriptionManager::set_subscribe_authorizer`. REFER transfers (RFC 3515
implicit subscriptions) and outbound subscriptions are unchanged.

This changes default behaviour, not the API: an application that accepted
inbound subscriptions without configuring anything now refuses them. To keep
accepting them, opt in per event package with
`SubscriptionPolicy::default().accept_event_packages(["presence"])`, or restore
the previous admission with `SubscriptionPolicy::accept_all()` (add
`.with_max_expires_secs(86400)` for the old one-day maximum).
