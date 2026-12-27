---
section: Fixed
breaking: false
---

- `rvoip-webrtc-stack`: a closed peer connection is freed once the application drops its handles. Before, each one stayed in memory until the process ended.
