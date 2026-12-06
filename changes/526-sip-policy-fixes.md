---
section: Fixed
breaking: false
---
TCP and TLS no longer count time spent waiting on the application against the
partial-frame deadline. A TLS receive backpressure pause longer than the
deadline (10 s by default) with part of the next message already buffered
used to close the connection; the pause now leaves the deadline untouched, and
the same holds for a slow caller of `TcpConnection::receive_frame`.

A `user_agent_product` rule in a JSON policy pack now screens only initial
INVITE, REGISTER and OPTIONS requests by default, so in-dialog BYE, ACK,
re-INVITE and CANCEL from a matching product still complete. Set the new
optional rule field `"initial_request_only": false` to screen every request.

An ingress policy configured for `0.0.0.0` or `[::]` now also applies to a
listener on a concrete address of the same family, port and transport, unless
an exact policy exists for that listener. A policy that matches no listener is
reported with a warning instead of being ignored silently.
