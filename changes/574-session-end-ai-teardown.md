---
section: Fixed
breaking: false
---
`rvoip-core`: ending a Session, including through
`close_conversation(.., true)`, now tears down the AI attachments on its
Connections. TTS is cancelled and the ASR stream is closed under the
provider teardown bound, followed by `AiDetached` (and `AiTeardownFailed` on a
slow or failed close). Before, the AI providers kept running after the Session
and Conversation had ended.
