---
section: Fixed
breaking: false
---
The task behind `SessionHandle::audio()` that delivers received audio now ends
with the call when the application keeps its `AudioReceiver` but no longer
reads it. Before, it waited for room in its full queue and stayed, with its
audio subscription, until the application read again or dropped the receiver.
