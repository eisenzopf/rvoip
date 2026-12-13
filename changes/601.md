---
section: Added
breaking: false
---
A failed call or out-of-dialog request now says which request failed and at
which stage. `SessionError::request_dispatch_reason()` returns the SIP method
and a `RequestDispatchReason`, for example `DestinationUnresolved` when an
INVITE or OPTIONS target host does not resolve. The error's text stays
redacted: it carries no addresses or headers. REGISTER failures report the
same reasons, and `register_dispatch_reason()` is unchanged.

`rvoip-sip-dialog` adds `RequestDispatchKind` and `RequestDispatchError`,
returned by new `*_classified` variants of `make_call*`,
`send_invite_with_*`, `send_request_in_dialog`, `plan_initial_invite` and the
out-of-dialog OPTIONS and MESSAGE sends. A failed initial-INVITE dispatch
exposes its kind through `InitialInviteDispatchError::dispatch_kind()` and
`InitialInviteDispatchCompletion::dispatch_kind()`. The existing methods and
their errors are unchanged.
