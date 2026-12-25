---
section: Fixed
breaking: false
---
A phone that is picked up seconds after its dial was cancelled now gets the
ACK and the BYE that end the call. Before, `SipAdapter` forgot a cancelled
dial after two seconds, and the person who picked up heard silence until the
phone gave up.
