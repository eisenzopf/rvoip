---
section: Breaking changes
breaking: true
---
`RvoipApp` starts a real UCTP listener over WebSocket.
`UctpConfig::websocket(bind, validator)` replaces the placeholder
`UctpConfig::bind`, whose `build()` always failed. Peers authenticate with a
bearer token, and core answers their `conversation.*` requests, each scoped to
the Conversations that peer created. The address is the new
`RvoipAppAddresses::uctp`, and `RvoipApp::uctp_adapter` returns the adapter.
The listener needs TLS (`UctpConfig::tls`) unless it is bound to loopback;
`UctpConfig::allow_plaintext()` is for TLS that ends in front of the app. A
UCTP customer goes through the same admission as SIP and WebRTC callers. The
new `RvoipAppBuilder::uctp_role` hook makes a peer an employee, `Customer` by
default: an employee is added to the directory, can be bridged into calls, and
never becomes a call. `drain` closes the port; `drain_for_shutdown` and
dropping the app disconnect every peer. Nothing of this runs unless UCTP is
configured.

How to migrate: replace `UctpConfig::bind(addr)` with
`UctpConfig::websocket(addr, validator)`, add `.tls(config)` or
`.allow_plaintext()` for an address that is not loopback, and allow
`Transport::Uctp` in `CustomerPolicy` for UCTP customers.
`AppError::UnsupportedTransport` is removed and `AppError::Uctp` added;
`RejectCause` gains `Employee`, so a `match` needs a wildcard arm. A struct
literal of `RvoipAppAddresses` needs the `uctp` field. See
docs/MIGRATING_0.6.md, "A UCTP listener in the app".
