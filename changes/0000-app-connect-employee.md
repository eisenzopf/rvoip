---
section: Breaking changes
breaking: true
---
`RvoipApp` connects a caller to any employee by name with
`Call::connect_employee(name)`, which returns a `ConnectedLeg`. An employee who
never answers no longer keeps ringing, and the caller stays on the call when the
employee leaves. What changes, and how to migrate:

- `Call::escalate_to_voice()` is removed. Call `call.connect_employee(name)`,
  for example with the assigned employee. `BridgeEvidence` is removed too:
  `ConnectedLeg` has the same IDs as methods (`bridge_id()`,
  `customer_connection()`, `employee_connection()`, `route()`), and
  `AppEvent::CallEstablished` carries `leg` instead of `evidence`.
- `connect_employee` does not text the caller. The built-in handler (an app
  without `on_call`) still says "Voice bridge established with the assigned
  employee."
- A SIP employee rings for 30 seconds before the app gives up, instead of 10.
  Set `RvoipAppBuilder::employee_ring_timeout` to keep 10. When the employee
  does not answer, the caller leaves, or the `connect_employee` future is
  dropped, the ringing now stops.
- An employee who does not answer, declines, or cannot be called gives the new
  `AppError::EmployeeUnavailable` instead of `AppError::Policy`. Add a wildcard
  arm when matching `AppError`.
- A call has one employee at a time: asking for the same employee again returns
  the same leg, and asking for another while one is connected returns
  `AppError::Policy`.
- An employee reached through `register_employee_connection` (WebRTC or UCTP)
  is on one call at a time; another call gets the new `AppError::EmployeeBusy`.
  Ending the call or the leg only unbridges that connection. When the
  connection ends it leaves the directory, and an employee's newest connection
  is preferred over older ones.
- `ConnectedLeg::ended()` resolves with a `LegEndReason` (`EmployeeLeft`,
  `HungUp` or `CallEnded`), and `ConnectedLeg::hang_up()` takes the employee off
  the call. The built-in handler ends a SIP caller's call when the employee
  leaves, and tells a WebRTC chat caller instead.

The wait for the employee to answer now reads core's lossless operational
event stream, so a lagging event broadcast can no longer delay or lose it.
