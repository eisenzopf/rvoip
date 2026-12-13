---
section: Fixed
breaking: false
---
With an application profile handler installed, an `auth.hello` or
`auth.response` whose payload carried a string `profile` field was routed to
profile dispatch, refused with 401, and failed the handshake. Now `auth.*`,
`ack` and `error` envelopes never reach a profile handler; on those types a
`profile` field is ordinary data.
