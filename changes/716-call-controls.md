---
section: Added
breaking: false
---
`RvoipApp` calls can be controlled from the handler: `Call::hold`, `resume`,
`send_dtmf`, `next_key`, `transfer` (blind, SIP callers only) and
`start_recording`. A transport that does not support a control returns an error.
