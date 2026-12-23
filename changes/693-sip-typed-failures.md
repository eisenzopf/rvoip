---
section: Breaking changes
breaking: true
---
A call the far end rejects with a final response from 300 to 699 now comes
back from every call wait as `SessionError::CallRejected { rejection }`,
instead of an `Other` error with redacted text. This covers
`Endpoint::call_and_wait`, the `SessionHandle` waits (`wait_for_answered`,
`wait_for_progress`, `wait_for_negotiated_media`, `wait_for_media_security`)
and the `StreamPeer` waits (`wait_for_answered`, `wait_for_progress`). Its
text is the status code and its standard reason phrase, such as
`call rejected: 486 Busy Here`; the phrase the far end sent is never shown.
Other final codes, and a call that ended or was cancelled before the wait
finished, are still reported as `Other`: they are not typed in this release.

`SessionError` and sip-dialog's `ApiError` are now `#[non_exhaustive]`.

How to migrate:

- `SessionError::call_rejection()` keeps working. Code that matched the old
  `Other` text for a rejection matches `SessionError::CallRejected { rejection, .. }`
  instead.
- Add a wildcard arm to every exhaustive `match` on `SessionError` or
  `ApiError`.
