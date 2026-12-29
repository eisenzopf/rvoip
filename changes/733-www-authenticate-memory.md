---
section: Fixed
breaking: false
---
Parsing a `WWW-Authenticate` header with a folded line no longer keeps a copy
of the value in memory for the life of the process.
