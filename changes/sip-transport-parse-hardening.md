---
section: Changed
breaking: false
---
SIP TCP and TLS connections now buffer at most 64 KiB for a single inbound
message (start line, headers and body), the same ceiling UDP datagrams and
WebSocket messages already have. A connection whose next message declares or
reaches a larger size is closed and its receive buffer released; other
connections are unaffected. This is a changed default: the previous ceiling
was the framing limit of 64 KiB of headers plus a 16 MiB body. Set the limit
with `Config::with_sip_stream_max_message_bytes`, or per transport with
`TcpFlowConfig::with_max_message_bytes` and
`TlsFlowConfig::with_max_message_bytes`; pass
`rvoip_sip_core::framing::MAX_SIP_MESSAGE_BYTES` to restore the earlier
behaviour. The default is exported as
`rvoip_sip_transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES`.

A UDP parse worker now keeps running when handling one datagram panics: the
datagram is dropped, counted as a parse failure, and logged at warn without
its contents. Later datagrams are still received. This applies to builds
where panics unwind; under `panic = "abort"` (the workspace release profile)
a panic still ends the process.

The SIP URI, Error-Info and Contact parsers, the Content-Disposition builder
and the JSON path accessor no longer print to stdout or stderr. The URI and
Error-Info paths used to write rejected input there; the remaining notes are
`tracing` debug events that carry no message content.
