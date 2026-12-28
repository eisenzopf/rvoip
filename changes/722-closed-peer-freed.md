---
section: Fixed
breaking: false
---
A closed WebRTC peer connection is now freed once the application drops its
handles. Before, each one stayed in memory until the process ended.
