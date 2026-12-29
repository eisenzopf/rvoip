---
section: Fixed
breaking: false
---
A WebRTC audio packet with an empty payload no longer reaches transcription or
AI attachments as an audio frame. Before, a provider that rejected an empty
frame stopped the transcription with a generic push failure, about every five
seconds on a Chromium leg.
