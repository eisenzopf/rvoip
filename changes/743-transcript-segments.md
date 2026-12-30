---
section: Added
breaking: false
---
Transcription runs started with `start_transcription_with` emit one segment event per result, with the speaker's participant, connection, stream, timing, confidence and language. The run also announces its start, the end of each leg and its own end, with why it stopped. Failures are typed and reported per leg.
