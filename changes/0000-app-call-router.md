---
section: Breaking changes
breaking: true
---
`RvoipApp` asks a `CallRouter` whether to take each caller and who the call is
assigned to, assignment is optional, and the employee directory can be
replaced. What changes, and how to migrate:

- `RvoipAppBuilder::assignment` is removed. Pass the same policy to
  `RvoipAppBuilder::router`: `.router(AssignmentPolicy::fixed("alice"))`.
  `AssignmentPolicy` is the built-in `CallRouter` and is now
  `#[non_exhaustive]`.
- Assignment is optional. Without a router the app takes every caller its
  limits allow and assigns none; before, it picked one of the named employees
  when no assignment was set. Add `.router(AssignmentPolicy::fixed(name))` to
  keep a fixed assignment.
- `Call::assigned_employee()` returns `Option<String>` instead of `&str`, and
  `AppEvent::ConversationStarted::assigned_employee` is an `Option<String>`.
  `AssignmentChanged` is emitted only when a call has an assignment. The new
  `Call::assign(employee)` changes it and emits `AssignmentChanged`.
- The built-in handler answers the escalation command with "No employee is
  available." when the call has no assignment.
- A custom router implements `CallRouter::route(&IncomingCall) ->
  CallDecision`: `Accept { assign_to }` or `Reject(RejectReason)`, where
  `RejectReason` is `Busy` (SIP 486), `Unavailable` (503), `Forbidden` (403) or
  `NotFound` (404). It runs in the caller's own task with
  `RvoipAppBuilder::router_timeout` (5 seconds by default); a router that runs
  out of time, panics, or assigns an employee the app does not allow turns the
  caller away with 503. An app without a router does no extra work per call.
- `RvoipAppBuilder::directory` replaces the built-in employee directory with an
  `EmployeeDirectory`. The app tells it each contact it learns and each
  connection that ends. `VoiceRoutingPolicy::transports()` lists the preferred
  order.
