---
section: Fixed
breaking: false
---
A 422 Session Interval Too Small that demands more than one day between
session refreshes is no longer followed. Before, any value was accepted, and
the call ran with a session timer that never came due.
