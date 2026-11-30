---
section: Changed
breaking: false
---
`rvoip-sip` now answers an inbound REFER that the application neither
accepts nor rejects within the 500 ms decision window with `603 Decline`
instead of `202 Accepted`. Applications that call `accept_refer` after
`Event::ReferReceived`, or return `true` from a `CallbackPeer`
`on_refer_received` hook, are unaffected. To keep the previous behaviour, set
`Config::auto_accept_unanswered_refer` to `true` (or use
`Config::with_auto_accept_unanswered_refer(true)`). The `refer_to` reported
for a SIP or SIPS Refer-To, and used when the REFER is accepted, no longer
carries embedded URI headers (`?name=value`) other than `Replaces`; the
unmodified header is still available on the event's `request`.
