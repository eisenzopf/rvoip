---
section: Fixed
breaking: false
---
The track passed to `on_track` now carries the SSRC and the codec that the
stream was received with. Before, `ssrcs()` was empty.
