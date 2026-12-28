---
section: Fixed
breaking: false
---
A lost audio packet no longer changes the frame size that later losses are
filled with. A loss between two packets with the same timestamp at the start
of a stream no longer stops its playout.
