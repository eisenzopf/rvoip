---
section: Fixed
breaking: false
---
The 2xx to a session refresh by re-INVITE is now ACKed as soon as it arrives.
Before, only a repeated 2xx was ACKed, so a peer could wait for the ACK and
hang up a healthy call.
