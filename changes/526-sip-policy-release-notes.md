---
section: Changed
breaking: false
---
Default-path changes that arrive with `rvoip-sip-policy`:

- TCP and TLS close a connection whose partially received SIP message is not
  completed within 10 s of socket wait time. Change it with
  `TcpFlowConfig::with_pending_read_timeout` or
  `TlsFlowConfig::with_pending_read_timeout`.
- WebSocket connections close on an oversize message or a WebSocket protocol
  error.
- The sip-core User-Agent parser accepts a comment between products, as in
  `Product (comment) Product`.
- The proxy sends no further forked INVITE once the request is cancelled or a
  branch returns a 2xx.
- Overload admission keeps a TLS decision cache (4,096 entries, 32 s) and
  replays a cached 503 to a repeated request. Early marking stops above about
  128 new TLS INVITEs per second.
- `ProxyCoordinator::new` returns an error instead of panicking when it cannot
  start.
