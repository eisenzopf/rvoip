---
section: Documentation
breaking: false
---
`PolicyEngine::reload`, `ReloadError::RevisionCapacity` and the
`rvoip-sip-policy` README explain when the live-revision bound is reached
(callers that keep a request snapshot, such as the proxy for up to 64 s, keep
its revision alive), that the error leaves the active pack serving, and how to
retry.
