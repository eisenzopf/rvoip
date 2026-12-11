---
section: Added
breaking: false
---
`EndpointIncomingCall::state()` and `IncomingCall::state()` return the current
`CallState` of the session that delivered an unanswered offer. Use it to tell
whether the caller is still ringing or has cancelled. The state is read
through that exact session. Once the session is retired, the methods return
`None`, even if a later call reuses its Call-ID. Reported by Nick6489.
