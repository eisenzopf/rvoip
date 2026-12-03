---
section: Fixed
breaking: false
---
The `rvoip-sip` integration tests bind OS-assigned loopback ports instead of
fixed ones, so two runs of the suite on one host (or tests in different test
binaries) no longer collide with `Address already in use` or time out talking
to another run's listener. Library behaviour is unchanged.
