---
section: Breaking changes
breaking: true
---
`RvoipApp` no longer loses a hangup when it falls behind. When the app runs the
calls, it now takes each caller from core's inbound admission gate and learns
that a caller left from core's operational event stream, both of which are
lossless. Authoritative mode is unchanged. What changes, and how to migrate:

- Every adapter registered on an app that runs its own calls must support
  core's fail-closed inbound admission, which means `lifecycle_capabilities()`
  returns `AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND`: authoritative
  liveness, an atomic inbound handoff and a terminal fallback. The SIP and
  WebRTC adapters the app starts already do. `Orchestrator::register` on
  `app.orchestrator()` now fails for any other adapter, and the error
  (`FAIL_CLOSED_INBOUND_REQUIRED`) names what it must declare. For your own
  adapter: return that constant, keep `is_connection_live` exact, deliver
  terminal events through the sink given to `install_lifecycle_sink` when the
  event queue cannot take them, and publish an inbound connection before any
  other event for it.
- `rvoip-amazon-a2a` does not have the atomic inbound handoff (its WebSocket
  server publishes `InboundConnection` as an ordinary event), so it can no
  longer be registered on an app that runs its own calls. Register it on an
  `Orchestrator` of its own until the adapter gains the handoff.
- `IngressHealth::admits_new_work` now turns false only when core's
  operational stream is lost. A lagging event broadcast used to turn it false
  too; that is now `IngressHealth::observational_loss`, a new field. The app's
  calls lose nothing in that case, because they read their messages again from
  the stored history, so a readiness probe should no longer fail on it. Read
  `observational_loss` if you rely on `subscribe_events` seeing every event.
- A call that fails is reported with fixed text from core's classification,
  for example `EndReason::Failed { detail: "SIP 486" }`, never with what the
  peer or adapter sent.
- The app raises core's `max_concurrent_setups` to at least the call limit
  plus 256 and never lowers it. That keeps room for core's per-connection
  media watchers at the call limit, and also allows that many calls to be set
  up at the same moment.

Calls now have a tenant. A call belongs to its caller's authenticated tenant
when it has one, and otherwise to the app's tenant, set with
`RvoipAppBuilder::tenant` (`"default"` unless set; a blank one fails `build`).
It used to be a random ID per process. Core's tenant quotas, set with
`Orchestrator::set_tenant_quotas`, therefore apply. A tenant without quotas is
limited only by `max_calls`, and a caller over a quota gets
`503 Service Unavailable` like one over the limit.
