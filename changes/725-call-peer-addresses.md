---
section: Fixed
breaking: false
---
A SIP application can now limit a call to the addresses of its carrier with
`Config::dialog_peers`. Requests from other sources are refused, and a peer can
no longer direct our requests or audio to an internal machine. The setting is
off by default. List the carrier's networks before you turn it on.
