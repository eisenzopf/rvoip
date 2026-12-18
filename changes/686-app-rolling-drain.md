---
section: Fixed
breaking: true
---
`RvoipApp::drain` leaves the calls in progress fully working, as a rolling
deploy needs. It used to stop core's adapter event handling, so a drained
app's calls lost their messages, DTMF and employee answers, and core could
keep their connections and Conversations after they ended.
`drain_for_shutdown` now waits for every call to be released before it stops
core's connection handling, so a drain followed by `drain_for_shutdown`
releases everything.

How to migrate: `drain` no longer makes the runtime refuse new adapters and
connection-side work. If you relied on that, call `drain_for_shutdown`.
`DrainOutcome::remaining_tasks` from `drain` now counts only the app's own
background hang-ups.
