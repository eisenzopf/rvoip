---
section: Fixed
breaking: true
---
Dropping an `RvoipApp` stops it. Its event loops and static HTTP server end,
core refuses new callers, and every call ends as the new
`CallEndReason::AppStopped`, hangs up its legs and is released. Before, a
dropped app kept running in the background and its calls with it.

How to migrate: keep the `RvoipApp` alive for as long as it should take calls,
for example in an `Arc` shared by your tasks. `CallEndReason` gains the
`AppStopped` variant; a `match` on it needs a wildcard arm, as it is
`#[non_exhaustive]`.
