---
section: Fixed
breaking: false
---
A STUN server URL without a port, such as `stun:stun.example.com`, now uses
the default port 3478. Before, it was skipped and the peer gathered no
server-reflexive candidate.
