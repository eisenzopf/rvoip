---
section: Fixed
breaking: false
---
The `rvoip-rtp-core` adaptive jitter buffer (`AdaptiveJitterBuffer`) now
compares RTP sequence numbers and timestamps with serial-number arithmetic
(RFC 3550, RFC 1982). Wrap-around at 65535 -> 0 and `u32::MAX` -> 0, and
extreme values, no longer overflow in debug builds or mis-order packets: a
packet from before a wrap plays before one after it, a full buffer drops its
oldest packet rather than its numerically lowest one, and the jitter estimate
across a timestamp wrap is the real step. A sequence-number jump backwards
beyond the reorder window is confirmed by a second consecutive packet, after
which the buffer resynchronizes on the new numbering (RFC 3550 §A.1).

The RTP payload type decoded as RFC 4733 telephone-event (DTMF) is now
configurable. `UdpRtpTransport` and `RtpSession` gain
`set_telephone_event_payload_type(Option<u8>)` and
`telephone_event_payload_type()`; the `rvoip-rtp-core` default stays 101.
`rvoip-media-core` sets it per session from its negotiated media: the
telephone-event payload type recorded with `MediaConfig::with_telephone_event`
(which `rvoip-sip` sets from the SDP answer) when there is one, otherwise 101
as before, except when 101 carries the session's negotiated audio codec.
Telephone events on a negotiated payload type other than 101 are now decoded
as DTMF, and payload type 101 carrying a negotiated codec is now delivered as
that codec's media instead of being decoded as DTMF. Opus and AMR accept 101
as their dynamic payload type. Telephone events on the decoded payload type
are still counted in the stream statistics. Sessions that negotiate
telephone-event on 101, or none, are unchanged.
