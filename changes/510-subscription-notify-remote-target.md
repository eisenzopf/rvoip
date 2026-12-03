---
section: Fixed
breaking: false
---
NOTIFY requests for an accepted subscription now go to the subscriber's
`Contact` and follow the SUBSCRIBE's `Record-Route` as their `Route`
(RFC 6665 §4.1.2, RFC 3261 §12.1.1), instead of being sent to the
subscriber's `From` URI. A re-SUBSCRIBE with a new `Contact` moves later
NOTIFYs to it. A SUBSCRIBE without a `Contact` keeps the `From` URI as its
target, and a SUBSCRIBE in a SIPS dialog whose `Contact` is not a SIPS URI is
answered `400 Bad Request` without keeping any state.
