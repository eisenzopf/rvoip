---
section: Fixed
breaking: false
---
The customer-escalation example (12) chats and calls again. Its page and
`--auto-proof` client now use one `rvoip-messages` DataChannel with the
`rvoip.data.v1` subprotocol for both directions. They still expected plain-text
replies on `rvoip-chat`, which rvoip stopped sending when `rvoip.data.v1`
framing was introduced. The wire format did not change; `WebRtcConfig` now
documents what an app chat client has to do.

The example also enables `rvoip`'s `opus` feature. Without it the bridge between
a WebRTC caller and a SIP employee is refused. Its media proof now listens while
the employee speaks, instead of judging the few frames left in the queue after.

`RvoipApp` now emits `AppEvent::CallFailed` when the employee cannot be dialled
or bridged. Before, only a missing or unregistered contact was reported. The
`reason` is now the text of the error that `escalate_to_voice` returns.
