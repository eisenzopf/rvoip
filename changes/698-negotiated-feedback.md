---
section: Fixed
breaking: false
---
The answering side of a WebRTC call now uses only the RTCP feedback types that
both sides agreed on. Before, its sender also kept types from the offer that
rvoip does not support.
