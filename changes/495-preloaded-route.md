---
section: Changed
breaking: false
---
`rvoip-sip-proxy` now applies a configurable policy to an initial
(out-of-dialog) request that carries a preloaded Route: a Route value that
remains after the proxy removes its own entry and that names neither a
configured local URI nor the proxy's Record-Route identity. The default,
`PreloadedRoutePolicy::Reject`, answers such a request with
`403 Forbidden`, so the route function always chooses the next hop of a new
request. `PreloadedRoutePolicy::Strip` removes the foreign Route values and
forwards to the route function's target. To keep the previous behaviour of
forwarding to the first preloaded Route, use
`ProxyRuntimeOptions::with_preloaded_route_policy(PreloadedRoutePolicy::Follow)`,
or `StatefulProxy::set_preloaded_route_policy` at runtime (for example on
`ProxyCoordinator::proxy()`). `ProxyRuntimeOptions::with_preloaded_route_hook`
and `StatefulProxy::set_preloaded_route_hook` decide per request. In-dialog
requests and Route values produced by the proxy's own Record-Route are
unchanged.
