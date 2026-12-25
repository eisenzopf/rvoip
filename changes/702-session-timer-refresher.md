---
section: Fixed
breaking: false
---
A SIP caller without session timers no longer refreshes a call, or ends it,
when the 2xx carries `Session-Expires` but names no refresher.
