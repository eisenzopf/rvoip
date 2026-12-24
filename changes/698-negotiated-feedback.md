---
section: Fixed
breaking: false
---
The answering side of a WebRTC call now uses only the RTCP feedback types that
both sides agreed on. Before, its sender kept types that the offer had not
named.
