---
section: Fixed
breaking: false
---
A REGISTER that cannot be dispatched now reports why.
`SessionError::register_dispatch_reason()` returns a `RegisterDispatchReason`:
`DestinationUnresolved`, `RequestBuildFailed`, `TransactionCreateFailed`,
`SendFailed`, `Timeout` or `Other`. For example, a registrar host that does not
resolve gives `DestinationUnresolved`. The registration API returns the error
as it is, no longer wrapped in `InternalError`. The error text stays redacted.
sip-dialog adds `UnifiedDialogApi::send_register_classified`, which returns the
matching typed `RegisterDispatchKind`. Reported by Nick6489.
