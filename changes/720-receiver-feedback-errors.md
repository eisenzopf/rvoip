---
section: Fixed
breaking: false
---
`write_rtcp` on a received WebRTC track now returns `ErrBufferFull` when its
queue is full and `ErrClosedPipe` when the connection has ended. Before, both
were `Error::Other` with a debug string.
