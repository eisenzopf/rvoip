---
section: Fixed
breaking: false
---
An answered outbound SIP call that the far end hangs up with a BYE now reaches
the Orchestrator as `Event::ConnectionEnded` with a normal end, whether or not
the call went through early media first. The BYE stops the call's media before
the session layer reports the end, and the adapter reported that media stop as
`ConnectionFailed` ("SIP media driver failed") instead, so an application
waiting for `ConnectionEnded` (for example to end a bridged peer leg) never saw
it. Inbound calls already reported a peer BYE this way.
