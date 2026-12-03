---
section: Fixed
breaking: false
---
The RTP transmit buffer no longer panics or mis-sizes its congestion
window during congestion avoidance when the window is 0 or at least
65,536 packets. The growth check used to truncate the window to 16 bits.
