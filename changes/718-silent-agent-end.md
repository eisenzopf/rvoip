---
section: Fixed
breaking: false
---
An AI attachment that ends while the caller sends no audio is reported at once.
Before, `Event::AiTerminated` waited for the next audio frame.
