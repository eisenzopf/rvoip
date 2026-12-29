---
section: Fixed
breaking: false
---
A transcription no longer loses its final text when it stops, the call hangs up or the audio ends. A provider that hangs while opening a stream no longer blocks starting or draining a transcription, and a stream that opens late is closed. Empty audio frames are no longer sent to the transcription provider. In a per-member Session transcription, one member's ended audio now stops only that member's transcript.
