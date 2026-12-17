---
section: Fixed
breaking: false
---
A message that arrives just before the sender hangs up is now delivered. If core
was still busy with earlier events when the connection ended, for example because
the message store was slow, it dropped messages it had already received. This
affected chat over WebRTC and in-dialog SIP MESSAGE, and also the result of a
transfer followed directly by a BYE. They are now reported before
`Event::ConnectionEnded`. Events for a connection that core has already ended
are still refused.

Two cases remain. An adapter holds at most 256 waiting events and drops new
messages when that queue is full. And a WebRTC caller's hangup travels on
another connection than its chat, so it can overtake a message that is still on
the way; a client should let the chat channel drain before it hangs up.
