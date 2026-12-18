---
section: Breaking changes
breaking: true
---
`RvoipApp` events name their call, an authoritative owner can hand callers to
the app with `RvoipApp::adopt`, and drains count calls. What changes, and how
to migrate:

- `AppEvent` is a struct, `{ call_id, at, kind }`, and the old variants are the
  `#[non_exhaustive]` enum `AppEventKind`. Match on `event.kind` with a
  wildcard arm. `InboundCallAccepted` is renamed `CallAccepted`; the other
  kinds keep their names and fields.
- New kinds: `CallRejected { connection_id, cause: RejectCause }` for each
  caller the app turns away, `EmployeeLeft { employee, reason }` when a
  connected employee's leg ends, and `CallEnded { reason, duration }` once the
  app has released a call.
- `RvoipApp::adopt(admission, CallSetup)` runs a caller from the authoritative
  admission gate as an app call, and returns it once accepted. Pass each event
  from the authoritative operational stream to
  `RvoipApp::observe_operational_event` so adopted calls end when their caller
  leaves. Do not accept or reject an adopted ticket yourself; a caller the app
  cannot take gives `AppError::CallRefused`.
- `AuthoritativeIngressConfig` gains `bounded_lifecycles` (off by default,
  `with_bounded_lifecycles()` turns it on) so that adopted calls are released.
  A struct literal of the config must add the field.
- `DrainOutcome::calls_remaining` reports the calls a drain left.
  `drain_for_shutdown` now waits within its budget until every call is
  released, and reports `completed: false` if one is left.
