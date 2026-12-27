---
section: Fixed
breaking: false
---

- `rvoip-core`: starting a recording no longer holds the Session while it waits for the Conversation. Under load, that could block the recording, a closing Conversation and everybody joining the call for good.
